//! WSL discovery tests. The command runner is injected, so these run anywhere.

use super::*;

/// A scripted command runner whose answers are set per test.
struct Fake {
    windows: bool,
    /// Program name -> stdout, or `None` for a failure.
    answers: std::collections::BTreeMap<String, Option<Vec<u8>>>,
    /// Every call, so a test can prove nothing but a query was run.
    calls: std::sync::Mutex<Vec<String>>,
}

impl Fake {
    fn new(windows: bool) -> Self {
        Self {
            windows,
            answers: std::collections::BTreeMap::new(),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn answer(mut self, program: &str, stdout: Option<&[u8]>) -> Self {
        self.answers
            .insert(program.to_owned(), stdout.map(<[u8]>::to_vec));
        self
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default()
    }
}

impl WslCommand for Fake {
    fn run(&self, program: &str, args: &[&str]) -> Option<Vec<u8>> {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(format!("{program} {}", args.join(" ")));
        }
        self.answers.get(program).cloned().flatten()
    }

    fn is_windows(&self) -> bool {
        self.windows
    }
}

fn utf16(text: &str) -> Vec<u8> {
    // A BOM and CRLF line endings, as `wsl.exe` emits.
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[test]
fn a_non_windows_host_is_unsupported_and_runs_nothing() {
    let fake = Fake::new(false);
    let probe = probe(&fake);
    assert_eq!(
        probe.availability,
        Availability::Unsupported("WSL is only available on Windows")
    );
    assert!(
        fake.calls().is_empty(),
        "no command may run off Windows: {:?}",
        fake.calls()
    );
    assert!(!probe.availability.should_scan());
}

#[test]
fn an_absent_lxss_key_means_not_installed() {
    // `reg query` fails when the key is absent: the "not installed" answer.
    let fake = Fake::new(true).answer("reg", None);
    let probe = probe(&fake);
    assert_eq!(probe.availability, Availability::NotInstalled);
    // And `wsl.exe` was never called, so the install stub cannot prompt.
    assert_eq!(
        fake.calls(),
        vec!["reg query HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Lxss".to_owned()]
    );
}

#[test]
fn installed_but_no_distro_running_is_reported_as_such() {
    let fake = Fake::new(true)
        .answer("reg", Some(b"key"))
        .answer("wsl.exe", Some(&utf16("")));
    let probe = probe(&fake);
    assert_eq!(probe.availability, Availability::NoRunningDistro);
    assert!(probe.distros.is_empty());
    assert!(!probe.availability.should_scan());
}

#[test]
fn only_running_distros_are_listed() {
    // `--running` is the only list consulted; a stopped distro never appears.
    let fake = Fake::new(true)
        .answer("reg", Some(b"key"))
        .answer("wsl.exe", Some(&utf16("Ubuntu-24.04\r\ndebian\r\n")));
    let probe = probe(&fake);
    assert_eq!(probe.availability, Availability::Available);
    let names = probe
        .distros
        .iter()
        .map(|distro| distro.name.clone())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["Ubuntu-24.04", "debian"]);
    // The probe listed running distros; it did not enter any of them.
    assert!(
        fake.calls()
            .iter()
            .all(|call| !call.starts_with("wsl.exe --distribution") && !call.contains(" -e ")),
        "a scan must not start a distro: {:?}",
        fake.calls()
    );
}

#[test]
fn duplicate_names_and_blank_lines_are_dropped() {
    let names = parse_running(&utf16("\r\nUbuntu\r\nUbuntu\r\n\r\ndebian\r\n"));
    assert_eq!(
        names.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
        vec!["Ubuntu", "debian"]
    );
}

#[test]
fn a_localised_no_distributions_line_is_not_a_distro() {
    let names = parse_running(&utf16("No running distributions.\r\n"));
    assert!(names.is_empty());
}

#[test]
fn utf16_output_with_stray_nulls_still_parses() {
    // Some builds emit a null after every character even after decoding.
    let mut bytes = utf16("Ubuntu");
    bytes.push(0);
    let names = parse_running(&bytes);
    assert_eq!(names.len(), 1);
    assert_eq!(names[0].name, "Ubuntu");
}

#[test]
fn an_odd_trailing_byte_does_not_panic() {
    let mut bytes = utf16("Ubuntu");
    bytes.push(0x41);
    let names = parse_running(&bytes);
    assert_eq!(names.len(), 1);
}

#[test]
fn a_disto_cap_bounds_a_pathological_machine() {
    let many = (0..200)
        .map(|index| format!("distro{index}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    let fake = Fake::new(true)
        .answer("reg", Some(b"key"))
        .answer("wsl.exe", Some(&utf16(&many)));
    let probe = probe(&fake);
    assert_eq!(probe.distros.len(), MAX_WSL_HOMES);
}

#[test]
fn home_candidates_cover_each_user_and_root() {
    let homes = home_candidates("Ubuntu", &["ana".to_owned(), "sam".to_owned()]);
    let rendered = homes
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        rendered,
        vec![
            r"\\wsl$\Ubuntu\home\ana",
            r"\\wsl$\Ubuntu\home\sam",
            r"\\wsl$\Ubuntu\root",
        ]
    );
}

#[test]
fn the_settings_toggle_is_offered_on_windows_but_not_elsewhere() {
    assert!(Availability::NotInstalled.offer_settings());
    assert!(Availability::NoRunningDistro.offer_settings());
    assert!(Availability::Available.offer_settings());
    assert!(!Availability::Unsupported("only on Windows").offer_settings());
}

#[test]
fn a_probe_failure_is_reported_rather_than_treated_as_empty() {
    let fake = Fake::new(true)
        .answer("reg", Some(b"key"))
        .answer("wsl.exe", None);
    let probe = probe(&fake);
    assert_eq!(
        probe.availability,
        Availability::ProbeFailed("wsl.exe could not list running distros")
    );
    assert!(!probe.availability.should_scan());
}

// --- de-duplication ---

use std::collections::BTreeSet;
use std::path::PathBuf;

#[test]
fn the_same_inode_under_two_paths_is_one_source() {
    // A host file and a WSL-side link to it are the same file, so the second is
    // dropped: counting both would double every token in it.
    let root = std::env::temp_dir().join(format!("tm-wsl-dedup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("session.jsonl");
    std::fs::write(&file, b"{}\n").unwrap();
    let hard_link = root.join("same-file.jsonl");
    std::fs::hard_link(&file, &hard_link).unwrap();

    let identity = file_identity(&file).expect("identity");
    assert_eq!(file_identity(&hard_link), Some(identity));

    let mut host = BTreeSet::new();
    host.insert(identity);
    let kept = deduplicate(&host, std::slice::from_ref(&hard_link));
    assert!(kept.is_empty(), "the same file must not be counted twice");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn distinct_files_are_all_kept() {
    let root = std::env::temp_dir().join(format!("tm-wsl-keep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let a = root.join("a.jsonl");
    let b = root.join("b.jsonl");
    std::fs::write(&a, b"{}\n").unwrap();
    std::fs::write(&b, b"{}\n").unwrap();

    let kept = deduplicate(&BTreeSet::new(), &[a.clone(), b.clone()]);
    assert_eq!(kept, vec![a, b]);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_unreadable_path_is_kept_not_silently_dropped() {
    // Failing to stat is not evidence of duplication.
    let missing = PathBuf::from("/nonexistent/wsl/session.jsonl");
    let kept = deduplicate(&BTreeSet::new(), std::slice::from_ref(&missing));
    assert_eq!(kept, vec![missing]);
}

#[test]
fn an_exact_duplicate_path_with_unreadable_identity_is_kept_once() {
    let missing = PathBuf::from("/nonexistent/wsl/session.jsonl");
    let kept = deduplicate(&BTreeSet::new(), &[missing.clone(), missing.clone()]);
    assert_eq!(kept.len(), 1);
}
