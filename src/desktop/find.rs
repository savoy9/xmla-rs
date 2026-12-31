//! Finds running copies of Power BI Desktop.

use std::{
    env, fs, io,
    net::{Ipv4Addr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// A running copy of Power BI Desktop (Windows only).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DesktopInstance {
    /// The port its engine listens on. It changes every time a report is opened.
    pub port: u16,
    /// When its engine started.
    pub started: SystemTime,
    /// The folder where its engine keeps the open model.
    pub workspace: PathBuf,
}

/// Finds the current user's running copies of Power BI Desktop, newest first (Windows only).
///
/// It reads the port files Desktop leaves in the user's profile and skips those of copies that
/// have closed.
pub fn find_desktop_instances() -> io::Result<Vec<DesktopInstance>> {
    let roots = [
        (
            "LOCALAPPDATA",
            r"Microsoft\Power BI Desktop\AnalysisServicesWorkspaces",
        ),
        // The Microsoft Store version.
        (
            "USERPROFILE",
            r"Microsoft\Power BI Desktop Store App\AnalysisServicesWorkspaces",
        ),
    ];
    let mut found = Vec::new();
    for (variable, folder) in roots {
        if let Some(base) = env::var_os(variable) {
            found.extend(read_workspaces(&Path::new(&base).join(folder))?);
        }
    }
    found.sort_by_key(|i| std::cmp::Reverse(i.started));
    let mut seen = Vec::new();
    found.retain(|i| {
        // A port can appear twice when a closed copy used it before.
        let is_new = !seen.contains(&i.port);
        seen.push(i.port);
        is_new && is_listening(i.port)
    });
    Ok(found)
}

fn read_workspaces(root: &Path) -> io::Result<Vec<DesktopInstance>> {
    let entries = match fs::read_dir(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut found = Vec::new();
    for entry in entries {
        let workspace = entry?.path();
        let file = workspace.join("Data").join("msmdsrv.port.txt");
        // A copy that is starting or closing has no readable file, which is not a failure.
        let (Ok(bytes), Ok(info)) = (fs::read(&file), fs::metadata(&file)) else {
            continue;
        };
        if let Some(port) = parse_port(&bytes) {
            found.push(DesktopInstance {
                port,
                started: info.modified()?,
                workspace,
            });
        }
    }
    Ok(found)
}

/// Desktop writes the number as UTF-16.
fn parse_port(bytes: &[u8]) -> Option<u16> {
    let digits: String = bytes
        .iter()
        .filter(|b| b.is_ascii_digit())
        .map(|b| char::from(*b))
        .collect();
    digits.parse().ok().filter(|port| *port != 0)
}

fn is_listening(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_port_files_and_skips_broken_ones() {
        let root = env::temp_dir().join(format!("xmla-rs-find-{}", std::process::id()));
        let utf16 = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        for (name, bytes) in [
            ("a", utf16("51234")),
            ("b", utf16("\u{feff}51235\r\n")),
            ("c", utf16("99999")),
        ] {
            fs::create_dir_all(root.join(name).join("Data")).unwrap();
            fs::write(root.join(name).join(r"Data\msmdsrv.port.txt"), bytes).unwrap();
        }
        fs::create_dir_all(root.join("starting")).unwrap();
        let mut ports: Vec<_> = read_workspaces(&root)
            .unwrap()
            .iter()
            .map(|i| i.port)
            .collect();
        fs::remove_dir_all(&root).unwrap();
        ports.sort_unstable();
        assert_eq!(ports, [51234, 51235]);
        assert!(
            read_workspaces(&root).unwrap().is_empty(),
            "no Desktop installed"
        );
    }
}
