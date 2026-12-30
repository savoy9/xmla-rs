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

#[derive(Clone, Default)]
struct Recording {
    subscription: String,
    commands: Arc<Mutex<Vec<String>>>,
    stalled: Arc<(Mutex<bool>, Condvar)>,
    block: Option<&'static str>,
    release: Arc<(Mutex<bool>, Condvar)>,
    metadata: String,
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
        if self.0.block.is_some_and(|s| request.envelope.contains(s)) {
            let (released, wake) = &*self.0.release;
            let (_released, wait) = wake
                .wait_timeout_while(released.lock().unwrap(), Duration::from_secs(5), |v| !*v)
                .unwrap();
            assert!(!wait.timed_out(), "blocked command not released");
        }
        self.1 = if request.envelope.contains("<BeginSession ") {
            OK.replace(
                "<Body>",
                "<Header><Session SessionId=\"S\"/></Header><Body>",
            )
            .into_bytes()
        } else if request.envelope.contains("DISCOVER_TRACE_EVENT_CATEGORIES") {
            discover_reply("string", &escape(&category(QueryBegin)))
        } else if request.envelope.contains("DISCOVER_XML_METADATA") {
            discover_reply("xmlDocument", &self.0.metadata)
        } else if request.envelope.contains("<Subscribe ") {
            self.0.subscription.as_bytes().to_vec()
        } else {
            OK.as_bytes().to_vec()
        };
        Ok(())
    }

    fn reply(&mut self) -> Result<Body<'_>> {
        if self.1 == SCHEMA.as_bytes() || self.1.is_empty() {
            return Ok(self.1.as_slice().chain(Stall(self.0.clone())).into());
        }
        Ok(self.1.as_slice().into())
    }
}

fn discover_reply(kind: &str, value: &str) -> Vec<u8> {
    format!(
        "<Envelope><Body><DiscoverResponse><root><schema><complexType name=\"row\">\
                <element name=\"Info\" type=\"{kind}\"/></complexType></schema>\
                <row><Info>{value}</Info></row></root></DiscoverResponse></Body></Envelope>"
    )
    .into_bytes()
}

fn category(class: EventClass) -> String {
    let columns: String = [0, 37, 39, 46, 47]
        .iter()
        .map(|id| format!("<EVENTCOLUMN><ID>{id}</ID></EVENTCOLUMN>"))
        .collect();
    format!(
        "<EVENTCATEGORY><EVENTLIST><EVENT><ID>{}</ID>\
                <EVENTCOLUMNLIST>{columns}</EVENTCOLUMNLIST><EVENTSUBCLASS><ID>777</ID></EVENTSUBCLASS>\
                </EVENT></EVENTLIST></EVENTCATEGORY>",
        class as u32
    )
}

impl Recording {
    fn connect(&self) -> crate::Connection {
        let options = ConnectOptions::default();
        crate::Connection::open(
            Arc::new(self.clone()),
            None,
            &options,
            Retrier::new(&options),
        )
        .unwrap()
    }

    fn release_and_wait(&self) {
        *self.release.0.lock().unwrap() = true;
        self.release.1.notify_all();
        let end = Instant::now() + Duration::from_secs(3);
        while Arc::strong_count(&self.commands) != 1 {
            assert!(Instant::now() < end, "worker still running");
            thread::sleep(Duration::from_millis(1));
        }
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
        ..Default::default()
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
        catalog.rows.push(vec![Value::Text(category(class))]);
    }
    (
        Trace::start(
            Registration::new(
                Arc::new(recording.clone()),
                Retrier::new(&context.options),
                &context,
            ),
            "s<1",
            classes,
            catalog,
            |id| before_create(id, &recording),
            None,
        ),
        recording,
    )
}

#[test]
fn queued_cancels_count_against_both_management_deadlines() {
    let recording = Recording {
        block: Some("<Cancel "),
        ..Default::default()
    };
    let mut connection = recording.connect();
    let cancel = connection.canceller();
    let worker = thread::spawn(move || cancel.cancel());
    let end = Instant::now() + Duration::from_secs(2);
    while recording.commands.lock().unwrap().len() < 2 {
        assert!(Instant::now() < end);
        thread::yield_now();
    }
    let deadline = || Instant::now() + Duration::from_millis(50);
    assert!(matches!(
        connection.start_trace_until(&[QueryBegin], deadline()),
        Err(Error::TraceDeadline { trace_id: None })
    ));
    let id = format!("{PREFIX}{ACTIVITY}");
    assert!(
        matches!(connection.delete_trace_until(&id, deadline()), Err(Error::TraceDeadline { trace_id: Some(saved) }) if saved == id)
    );
    drop(connection);
    recording.release_and_wait();
    worker.join().unwrap().unwrap();
    assert_eq!(recording.commands.lock().unwrap().len(), 2);
}

#[test]
fn late_discovery_or_id_save_cannot_create_a_trace() {
    for block in [Some("DISCOVER_TRACE_EVENT_CATEGORIES"), None] {
        let recording = Recording {
            block,
            ..Default::default()
        };
        let release = recording.release.clone();
        let invoked = Arc::new(AtomicBool::new(false));
        let called = invoked.clone();
        let result = recording.connect().start_trace_with_id_until(
            &[QueryBegin],
            Instant::now() + Duration::from_millis(150),
            move |_| {
                called.store(true, Ordering::SeqCst);
                let (_released, wait) = release
                    .1
                    .wait_timeout_while(release.0.lock().unwrap(), Duration::from_secs(5), |v| !*v)
                    .unwrap();
                assert!(!wait.timed_out());
                Ok(())
            },
        );
        assert!(matches!(
            result,
            Err(Error::TraceDeadline { trace_id: None })
        ));
        recording.release_and_wait();
        assert_eq!(invoked.load(Ordering::SeqCst), block.is_none());
        assert_eq!(recording.commands.lock().unwrap().len(), 2);
    }
}

#[test]
fn late_create_and_stalled_readiness_return_the_saved_id_without_waiting_for_cleanup() {
    for block in ["<Create ", "<Delete "] {
        let recording = Recording {
            block: Some(block),
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        let result = recording.connect().start_trace_with_id_until(
            &[QueryBegin],
            start + Duration::from_millis(200),
            move |id| {
                tx.send(id.to_owned()).unwrap();
                Ok(())
            },
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        let id = rx.try_recv().unwrap();
        assert!(
            matches!(result, Err(Error::TraceDeadline { trace_id: Some(saved) }) if saved == id)
        );
        recording.release_and_wait();
        let commands = recording.commands.lock().unwrap();
        assert!(
            commands
                .last()
                .unwrap()
                .contains(&format!("<TraceID>{id}</TraceID>"))
        );
        assert_eq!(
            commands.iter().filter(|c| c.contains("<Delete ")).count(),
            1
        );
        assert_eq!(
            commands.iter().any(|c| c.contains("<Subscribe ")),
            block == "<Delete "
        );
    }
}

#[test]
fn stop_bounds_deletion_and_never_replays_a_late_delete() {
    for block in [None, Some("<Delete ")] {
        let recording = Recording {
            subscription: SCHEMA.into(),
            block,
            ..Default::default()
        };
        let trace = recording
            .connect()
            .start_trace_until(&[QueryBegin], Instant::now() + Duration::from_secs(2))
            .unwrap();
        let id = trace.id().to_owned();
        let result = trace.stop_until(Instant::now() + Duration::from_millis(200));
        if block.is_some() {
            assert!(
                matches!(result, Err(Error::TraceDeadline { trace_id: Some(saved) }) if saved == id)
            );
        } else {
            result.unwrap();
        }
        recording.release_and_wait();
        assert!(*recording.stalled.0.lock().unwrap());
        assert_eq!(
            recording
                .commands
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.contains("<Delete "))
                .count(),
            1
        );
    }
}

#[test]
fn bounded_delete_still_checks_the_name_and_reports_an_in_flight_delete() {
    let id = format!("{PREFIX}{ACTIVITY}");
    for (name, block) in [("other", None), (&*id, Some("<Delete ")), (&*id, None)] {
        let recording = Recording {
            metadata: format!(
                "<Server><Traces><Trace><ID>{id}</ID><Name>{name}</Name></Trace></Traces></Server>"
            ),
            block,
            ..Default::default()
        };
        let result = recording
            .connect()
            .delete_trace_until(&id, Instant::now() + Duration::from_millis(200));
        if name != id {
            assert!(matches!(result, Err(Error::InvalidInput(_))));
        } else if block.is_some() {
            assert!(
                matches!(result, Err(Error::TraceDeadline { trace_id: Some(saved) }) if saved == id)
            );
        } else {
            result.unwrap();
        }
        recording.release_and_wait();
        assert_eq!(
            recording
                .commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.contains("<Delete ")),
            name == id
        );
    }
}

#[test]
fn paused_wait_keeps_request_storage_and_metrics_together_in_issue_order() {
    let classes = [
        QueryBegin,
        VertiPaqSeQueryBegin,
        VertiPaqSeQueryEnd,
        QueryEnd,
        ExecutionMetrics,
    ];
    let next = ActivityId::new_v4();
    let events = |id: &str| {
        classes
            .iter()
            .map(|&class| {
                row(
                    class,
                    if matches!(class, VertiPaqSeQueryBegin | VertiPaqSeQueryEnd) {
                        "child"
                    } else {
                        id
                    },
                    "",
                )
            })
            .collect::<String>()
    };
    let body = format!(
        "{SCHEMA}{}{}{END}",
        events(ACTIVITY),
        events(&next.to_string())
    );
    let (trace, _) = replay(&body, &classes);
    let mut trace = trace.unwrap();
    // Queue both complete queries before counting cancellation polls.
    assert!(matches!(
        trace.join(),
        Err(Error::IncompleteTrace("subscription ended early"))
    ));
    let activity = ACTIVITY.parse().unwrap();
    let deadline = || Instant::now() + Duration::from_secs(2);
    // Stop between each pair of events, including QueryEnd and ExecutionMetrics.
    for _ in 1..classes.len() {
        let mut first = true;
        assert!(
            trace
                .query_events_until(activity, deadline(), || !std::mem::take(&mut first))
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            trace.recv_timeout(Duration::ZERO),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            trace.query_events_until(next, deadline(), || false),
            Err(Error::InvalidInput(_))
        ));
        assert!(
            trace
                .query_events_until(activity, Instant::now(), || false)
                .unwrap()
                .is_none()
        );
    }
    let events = trace
        .query_events_until(activity, deadline(), || false)
        .unwrap()
        .unwrap();
    assert_eq!(events.iter().map(|e| e.class).collect::<Vec<_>>(), classes);
    assert_eq!(
        trace
            .query_events(next, Duration::from_secs(2))
            .unwrap()
            .len(),
        classes.len()
    );
}

#[test]
fn cancelling_an_idle_wait_leaves_the_subscriber_running() {
    let (trace, recording) = replay(SCHEMA, &[QueryBegin, QueryEnd]);
    let mut trace = trace.unwrap();
    let start = Instant::now();
    let events = trace
        .query_events_until(
            ActivityId::new_v4(),
            start + Duration::from_secs(10),
            || start.elapsed() >= Duration::from_millis(30),
        )
        .unwrap();
    assert!(events.is_none());
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(!*recording.stalled.0.lock().unwrap());
    trace.stop().unwrap();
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
