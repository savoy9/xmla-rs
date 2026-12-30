use super::{EventClass::*, *};
use crate::{
    ConnectOptions, Value,
    soap::Request,
    transport::{Body, Interrupt, Transport},
};
use std::{io::Read, sync::Condvar};

const ACTIVITY: &str = "eeaabbcc-1122-4334-8567-123456789abc";
const SCHEMA: &str = r#"<Envelope><Body><ExecuteResponse><return><root><schema><complexType name="row">
    <element name="EventClass" type="int"/>
    <element name="EventSubclass" type="long"/>
    <element name="ActivityID" type="uuid"/>
    <element name="RequestID" type="uuid"/>
    <element name="SessionID" type="string"/>
    <element name="StartTime" type="dateTime"/>
    <element name="EndTime" type="dateTime"/>
    <element name="CPUTime" type="long"/>
    <element name="Duration" type="long"/>
    <element name="TextData" type="string"/>
    <element name="IntegerData" type="long"/>
</complexType></schema>"#;
const END: &str = "</root></return></ExecuteResponse></Body></Envelope>";
const OK: &str =
    "<Envelope><Body><ExecuteResponse><return><root/></return></ExecuteResponse></Body></Envelope>";
const FAULT: &str =
    "<Envelope><Body><Fault><faultstring>failed</faultstring></Fault></Body></Envelope>";

fn row(class: EventClass, activity: &str, extra: &str) -> String {
    format!(
        "<row><EventClass>{}</EventClass><ActivityID>{activity}</ActivityID>\
        <RequestID>req</RequestID>{extra}</row>",
        class as u32
    )
}

#[derive(Clone)]
struct Recording {
    subscription: String,
    commands: Arc<Mutex<Vec<String>>>,
    stalled: Arc<(Mutex<bool>, Condvar)>,
}

impl Route for Recording {
    fn open(&self) -> Result<Box<dyn Transport>> {
        Ok(Box::new(Replay(self.clone(), Vec::new())))
    }

    fn open_subscription(
        &self,
        timeout: Duration,
        interrupt: &Interrupt,
    ) -> Result<Box<dyn Transport>> {
        assert_eq!(timeout, Duration::from_secs(360));
        let stalled = self.stalled.clone();
        interrupt.register(move || {
            *stalled.0.lock().unwrap() = true;
            stalled.1.notify_all();
        })?;
        self.open()
    }
}

struct Replay(Recording, Vec<u8>);

struct Stall(Recording);

impl Read for Stall {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        let (interrupted, wake) = &*self.0.stalled;
        let (_interrupted, wait) = wake
            .wait_timeout_while(interrupted.lock().unwrap(), Duration::from_secs(3), |i| !*i)
            .unwrap();
        assert!(!wait.timed_out(), "subscription wasn't interrupted");
        Ok(0)
    }
}

impl Transport for Replay {
    fn send(&mut self, request: &Request) -> Result<()> {
        self.0
            .commands
            .lock()
            .unwrap()
            .push(request.envelope.clone());
        self.1 = if request.envelope.contains("<Subscribe ") {
            self.0.subscription.as_bytes().to_vec()
        } else {
            OK.as_bytes().to_vec()
        };
        Ok(())
    }

    fn reply(&mut self) -> Result<Body<'_>> {
        if self.1 == SCHEMA.as_bytes() {
            return Ok(self.1.as_slice().chain(Stall(self.0.clone())).into());
        }
        Ok(self.1.as_slice().into())
    }
}

fn replay(body: &str, classes: &[EventClass]) -> (Result<Trace>, Recording) {
    replay_with_id(body, classes, |_, _| Ok(()))
}

fn replay_with_id(
    body: &str,
    classes: &[EventClass],
    before_create: impl FnOnce(&str, &Recording) -> Result<()>,
) -> (Result<Trace>, Recording) {
    let recording = Recording {
        subscription: body.into(),
        commands: Arc::default(),
        stalled: Arc::default(),
    };
    let context = Context {
        catalog: None,
        act_as: false,
        options: ConnectOptions::default()
            .timeout(Duration::from_secs(10))
            .application_name("test & probe"),
    };
    let mut catalog = Rowset::default();
    for &class in classes {
        let columns: String = [0, 37, 39, 46, 47]
            .iter()
            .map(|id| format!("<EVENTCOLUMN><ID>{id}</ID></EVENTCOLUMN>"))
            .collect();
        catalog.rows.push(vec![Value::Text(format!(
            "<EVENTCATEGORY><EVENTLIST><EVENT><ID>{}</ID>\
            <EVENTCOLUMNLIST>{columns}</EVENTCOLUMNLIST><EVENTSUBCLASS><ID>777</ID></EVENTSUBCLASS>\
            </EVENT></EVENTLIST></EVENTCATEGORY>",
            class as u32
        ))]);
    }
    (
        Trace::start(
            Arc::new(recording.clone()),
            Retrier::new(&context.options),
            &context,
            "s<1",
            classes,
            catalog,
            |id| before_create(id, &recording),
        ),
        recording,
    )
}

#[test]
fn the_saved_id_identifies_the_trace_even_if_startup_fails() {
    let mut saved = String::new();
    let (trace, recording) = replay_with_id(FAULT, &[QueryBegin], |id, recording| {
        assert!(recording.commands.lock().unwrap().is_empty());
        saved = id.to_owned();
        Ok(())
    });
    assert!(trace.is_err());
    let commands = recording.commands.lock().unwrap();
    assert!(commands[0].contains(&format!("<ID>{saved}</ID><Name>{saved}</Name>")));
    assert!(
        commands
            .last()
            .unwrap()
            .contains(&format!("<TraceID>{saved}</TraceID>"))
    );
}

#[test]
fn failing_to_save_the_id_sends_neither_create_nor_delete() {
    let (trace, recording) = replay_with_id("", &[QueryBegin], |_, _| {
        Err(std::io::Error::other("save failed").into())
    });
    assert!(matches!(trace, Err(Error::Io(_))));
    assert!(recording.commands.lock().unwrap().is_empty());
    let (trace, _) = replay_with_id("", &[], |_, _| panic!("invalid selection reached save"));
    assert!(matches!(trace, Err(Error::InvalidInput(_))));
}

#[test]
fn the_stop_time_starts_after_saving_the_id() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let mut saved = SystemTime::now();
    let (trace, recording) = replay_with_id(FAULT, &[QueryBegin], |_, _| {
        // StopTime is written with whole-second precision. Cross one tick while saving.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        thread::sleep(Duration::from_secs(1) - Duration::from_nanos(now.subsec_nanos().into()));
        saved = SystemTime::now();
        Ok(())
    });
    assert!(trace.is_err());
    let earliest = chrono::DateTime::<chrono::Utc>::from(saved + Duration::from_secs(300));
    let commands = recording.commands.lock().unwrap();
    let (_, time) = commands[0].split_once("<StopTime>").unwrap();
    let (time, _) = time.split_once("</StopTime>").unwrap();
    assert!(
        chrono::DateTime::parse_from_rfc3339(time)
            .unwrap()
            .timestamp()
            >= earliest.timestamp()
    );
}

#[test]
fn an_undrained_subscription_cannot_block_stop() {
    let rows = row(QueryBegin, ACTIVITY, "").repeat(4097);
    let (trace, recording) = replay(&format!("{SCHEMA}{rows}{END}"), &[QueryBegin]);
    let trace = trace.unwrap();
    // Let the worker hit the full queue before stopping it.
    let (interrupted, wake) = &*recording.stalled;
    let (interrupted, _) = wake
        .wait_timeout_while(interrupted.lock().unwrap(), Duration::from_secs(5), |i| !*i)
        .unwrap();
    assert!(*interrupted);
    drop(interrupted);
    trace.stop().unwrap();
    assert_eq!(Arc::strong_count(&recording.commands), 1);
}

#[test]
fn stopping_or_dropping_joins_the_stalled_subscriber() {
    for stop in [true, false] {
        let (trace, recording) = replay(SCHEMA, &[QueryBegin]);
        let trace = trace.unwrap();
        if stop {
            trace.stop().unwrap();
        } else {
            drop(trace);
        }
        assert!(*recording.stalled.0.lock().unwrap());
        assert_eq!(Arc::strong_count(&recording.commands), 1);
        assert_eq!(recording.commands.lock().unwrap().len(), 3);
    }
}

#[test]
fn subscribe_outlives_a_short_query_timeout() {
    let (trace, recording) = replay(&format!("{SCHEMA}{END}"), &[QueryBegin]);
    trace.unwrap().stop().unwrap();
    let commands = recording.commands.lock().unwrap();
    assert!(commands[0].contains("<Timeout>10</Timeout>"));
    assert!(commands[1].contains("<Timeout>300</Timeout>"));
    assert!(commands[2].contains("<Timeout>10</Timeout>"));
}

#[test]
fn unrelated_metrics_can_arrive_after_query_begin() {
    let begin = row(QueryBegin, ACTIVITY, "");
    let end = row(QueryEnd, ACTIVITY, "");
    let discover = row(ExecutionMetrics, "12345678-1234-4123-8123-123456789abc", "")
        .replace(">req<", ">discover<");
    let metrics = row(ExecutionMetrics, ACTIVITY, "");
    let (trace, _) = replay(
        &format!("{SCHEMA}{begin}{end}{discover}{metrics}{END}"),
        &[QueryBegin, QueryEnd, ExecutionMetrics],
    );
    let events = trace
        .unwrap()
        .query_events(ACTIVITY.parse().unwrap(), Duration::from_secs(2))
        .unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].activity_id(), Some(ACTIVITY));
}

#[test]
fn a_query_and_its_storage_activity_share_only_the_request() {
    let discover = row(ExecutionMetrics, "12345678-1234-4123-8123-123456789abc", "")
        .replace(">req<", ">discover<");
    let begin = row(
        QueryBegin,
        &ACTIVITY.to_uppercase(),
        "<TextData>secret &amp; more</TextData><SessionID>s</SessionID>",
    );
    let scan = row(
        VertiPaqSeQueryBegin,
        "12345678-1234-4123-8123-123456789ABC",
        "<EventSubclass>1</EventSubclass>",
    );
    let done = row(
        VertiPaqSeQueryEnd,
        "12345678-1234-4123-8123-123456789abc",
        "<EventSubclass>1</EventSubclass><IntegerData>5</IntegerData>",
    );
    let end = row(
        QueryEnd,
        ACTIVITY,
        "<StartTime>2026-03-10T10:20:30</StartTime><EndTime>2026-03-10T10:20:31</EndTime><CPUTime>0</CPUTime><Duration>1000</Duration>",
    );
    let metrics = row(ExecutionMetrics, ACTIVITY, "<TextData/>");
    let (trace, recording) = replay(
        &format!("{SCHEMA}{discover}{begin}{scan}{done}{end}{metrics}{END}"),
        &[
            QueryBegin,
            QueryEnd,
            VertiPaqSeQueryBegin,
            VertiPaqSeQueryEnd,
            ExecutionMetrics,
        ],
    );
    let mut trace = trace.unwrap();
    let events = trace
        .query_events(ACTIVITY.parse().unwrap(), Duration::from_secs(2))
        .unwrap();
    assert_eq!(events.len(), 5);
    assert_eq!(events[0].text_data(), Some("secret & more"));
    assert_eq!(events[0].session_id(), Some("s"));
    assert!(!format!("{events:?}").contains("secret"));
    assert_eq!(events[1].duration(), None);
    assert_eq!(events[2].fields()["IntegerData"], Value::Integer(5));
    assert_eq!(events[3].cpu_time(), Some(0));
    assert_eq!(events[3].duration(), Some(1000));
    assert!(events[3].start_time() < events[3].end_time());
    assert_eq!(events[4].text_data(), Some(""));
    assert_eq!(events[4].session_id(), None);
    assert!(trace.recv_timeout(Duration::from_secs(2)).is_err());
    trace.stop().unwrap();
    let commands = recording.commands.lock().unwrap();
    assert_eq!(commands.len(), 3);
    assert!(commands[0].contains("test &amp; probe"));
    assert!(commands[0].contains("s&lt;1"));
    assert!(!commands[0].contains("777"));
    assert!(commands[2].contains("<Delete "));
}

#[test]
fn lost_events_never_complete_a_measurement() {
    let begin = row(QueryBegin, ACTIVITY, "");
    let end = row(QueryEnd, ACTIVITY, "");
    let scan = row(VertiPaqSeQueryBegin, "child", "");
    let metrics = row(ExecutionMetrics, ACTIVITY, "");
    let mixed = scan.replace(">req<", ">other<");
    let same_request = metrics.replace(ACTIVITY, "12345678-1234-4123-8123-123456789abc");
    let same_activity = metrics.replace(">req<", ">other<");
    let wrong_activity = end.replace(ACTIVITY, "12345678-1234-4123-8123-123456789abc");
    for body in [
        format!("{end}{metrics}{END}"),
        format!("{begin}{metrics}{END}"),
        format!("{begin}{end}{END}"),
        format!("{begin}{scan}{end}{metrics}{END}"),
        format!("{begin}{mixed}{end}{metrics}{END}"),
        format!("{begin}{same_request}{end}{metrics}{END}"),
        format!("{begin}{same_activity}{end}{metrics}{END}"),
        format!("{begin}{wrong_activity}{metrics}{END}"),
        format!("{begin}<Warning Description=\"event lost\"/>{end}{metrics}{END}"),
        format!("{begin}<row><EventClass>65535</EventClass></row>{end}{metrics}{END}"),
        format!("{begin}<row>"),
    ] {
        let (trace, _) = replay(
            &format!("{SCHEMA}{body}"),
            &[
                QueryBegin,
                QueryEnd,
                VertiPaqSeQueryBegin,
                VertiPaqSeQueryEnd,
                ExecutionMetrics,
            ],
        );
        assert!(
            trace
                .unwrap()
                .query_events(ACTIVITY.parse().unwrap(), Duration::from_secs(2))
                .is_err()
        );
    }
}

#[test]
fn failed_subscribe_still_deletes_the_trace() {
    let (trace, recording) = replay(FAULT, &[QueryBegin]);
    assert!(trace.is_err());
    assert!(
        recording
            .commands
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("<Delete ")
    );
}

#[test]
fn listing_requires_the_trace_collection_and_recognizes_only_matching_names_and_ids() {
    let id = format!("{PREFIX}{ACTIVITY}");
    let metadata = |s: &str| Rowset {
        rows: vec![vec![Value::Xml(format!(
            "<METADATA><Server>{s}</Server></METADATA>"
        ))]],
        ..Default::default()
    };
    let traces = list(metadata(&format!(
        "<Traces><Trace><Name>{id}</Name><ID>{id}</ID></Trace>\
        <Trace><Name>A &amp; B</Name><ID>{id}</ID></Trace>\
        <Trace><Name>{PREFIX}test</Name><ID>{PREFIX}test</ID></Trace></Traces>"
    )))
    .unwrap();
    assert!(traces[0].is_driver_trace());
    assert_eq!(traces[1].name, "A & B");
    assert!(!traces[1].is_driver_trace());
    assert!(!traces[2].is_driver_trace());
    assert!(list(metadata("<Traces/>")).unwrap().is_empty());
    assert!(list(metadata("<Databases/>")).is_err());
}
