// SPDX-License-Identifier: MPL-2.0
//! Fresh processes share only an isolated app state folder and one input pipe.
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const EXE: &str = env!("CARGO_BIN_EXE_wathaeq");
const ID: &str = "11111111-1111-1111-1111-111111111111";
const HANDLE: &str = "22222222-2222-2222-2222-222222222222";
const BOOK: &str = "33333333-3333-3333-3333-333333333333";
const NIL: &str = "00000000-0000-0000-0000-000000000000";
const SELECT: &str = "--hub-select";
const REQUEST: &str = "--hub-request";
const RECENT: &str = "--hub-recent";

struct State(PathBuf);

impl State {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "wathaeq-canary-{}-{}-{}",
            NEXT.fetch_add(1, Ordering::Relaxed),
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn app(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.0.join("Library/Application Support/Wathaeq")
        } else {
            self.0.join("Wathaeq")
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut bytes = (body.len() as u32).to_be_bytes().to_vec();
    bytes.extend(body);
    bytes
}

fn exchange(exe: &Path, state: &State, mode: &str, bytes: &[u8]) -> Option<Vec<u8>> {
    let mut cmd = Command::new(exe);
    let fixture = exe != Path::new(EXE);
    if fixture {
        cmd.args(["--exact", "authenticated_child", "--ignored"])
            .env("WATHAEQ_TEST_CHILD_MODE", mode);
    } else {
        cmd.arg(mode);
    }
    let mut child = cmd
        .current_dir(&state.0)
        .env("HOME", &state.0)
        .env("LOCALAPPDATA", &state.0)
        .env("XDG_DATA_HOME", &state.0)
        .env("WATHAEQ_HUB_TEST", "canary-token")
        .env("RUST_LOG", "trace")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let data = bytes.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = input.write_all(&data);
    });
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("Hub child entered GUI startup or blocked on its pipes");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    writer.join().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.stderr.is_empty());
    // libtest owns the helper's stdout. Keep the exact bytes written by
    // the handler separate from its progress messages.
    let reply = if fixture {
        let path = state.0.join("reply.bin");
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(path).unwrap();
        bytes
    } else {
        output.stdout
    };
    if !output.status.success() {
        assert_eq!(output.status.code(), Some(1));
        assert!(reply.is_empty());
        return None;
    }
    Some(reply)
}

// This adapter is compiled only in the integration test. There is no
// environment or command-line override for the shipping parent check.
#[test]
#[ignore = "invoked in a dedicated subprocess by the pipe tests"]
fn authenticated_child() {
    let Some(flag) = std::env::var_os("WATHAEQ_TEST_CHILD_MODE") else {
        return;
    };
    let mode = wathaeq_core::hub::Mode::from_args(&[flag]).unwrap();
    let out = fs::File::create_new("reply.bin").unwrap();
    let folder = wathaeq_slint::data_folder().unwrap();
    let code = wathaeq_core::hub::run(mode, &folder, std::io::stdin().lock(), out);
    if code != std::process::ExitCode::SUCCESS {
        std::process::exit(1)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn status(expires: u64) -> String {
    format!(
        r#"{{"v":1,"request_id":"{ID}","expires":{expires},"scope_handle":"{HANDLE}","target_app":"wathaeq","kind":"Status"}}"#
    )
}

fn recent(expires: u64) -> String {
    format!(
        r#"{{"v":1,"request_id":"{BOOK}","expires":{expires},"scope_handle":"{HANDLE}","bookmark":"{BOOK}"}}"#
    )
}

#[test]
fn untrusted_parent_gets_no_metadata_or_disk_activity() {
    let state = State::new();
    for (flag, input) in [
        (SELECT, vec![]),
        (REQUEST, frame(status(now() + 30).as_bytes())),
        (RECENT, frame(recent(now() + 30).as_bytes())),
    ] {
        assert!(exchange(Path::new(EXE), &state, flag, &input).is_none());
    }
    assert_eq!(state.0.read_dir().unwrap().count(), 0);
}

#[test]
fn signed_out_protocol_rejects_bad_frames_and_replays_across_processes() {
    let state = State::new();
    let helper = std::env::current_exe().unwrap();
    let receiver = helper.as_path();
    let send = |mode, input: &[u8]| exchange(receiver, &state, mode, input);
    assert!(send(SELECT, &[]).is_none());
    assert!(!state.app().join("hub").exists());
    let expires = now() + 45;
    let request = status(expires);
    let bookmark = recent(expires);
    for bad in [
        status(0),
        status(now()),
        status(now() + 600),
        request.replace("wathaeq", "rosoom"),
        request.replace(ID, NIL),
        request.replace(HANDLE, NIL),
        request.replace(ID, "AAAAAAAA-1111-1111-1111-111111111111"),
        request.replace("Status", "Wake"),
        request.replace("}", r#","kind":"Status"}"#),
        request.replace("}", r#","unexpected":{"v":1}}"#),
        request.replace("}", r#","reference":"canary,token"}"#),
        request.replace("Status", "OpenRef"),
        request.replace("Status", "canary\nraw"),
        request.replace("Status", r"\uD800"),
        request.replace("Status", r"\uDC00"),
        request.replace("Status", r"\uD800\u0041"),
        request.replace("Status", r"\x53tatus"),
        request.replace("\"v\":1", r#""v":1,"\u0076":1"#),
        request.replace("\"v\":1", r#""v":1,"canary-title":"canary-account/token""#),
        request.replace("\"v\":1", r#""v":1,"change_seq":true"#),
        request.replace(
            "\"kind\":\"Status\"",
            &format!(r#""kind":"OpenRef","reference":"maktab://open/ae/{ID}/{BOOK}""#),
        ),
        request.replace("}", r#","change_seq":null}"#),
        request.replace("}", r#","reference":null}"#),
        request.replace("}", r#","bookmark":null}"#),
        request.replace("}", r#","k\u0069nd":"Status"}"#),
        format!(r#"[1,"{ID}","{HANDLE}",{expires},"wathaeq","Status"]"#),
        format!("{request}{{}}"),
        bookmark.clone(),
        request.replace("}", ",}"),
    ] {
        assert!(send(REQUEST, &frame(bad.as_bytes())).is_none());
    }
    for number in [
        "01",
        "-1",
        "+1",
        "1.0",
        "1e0",
        "true",
        "null",
        "18446744073709551616",
    ] {
        let bad = request.replace("\"v\":1", &format!("\"v\":{number}"));
        assert!(send(REQUEST, &frame(bad.as_bytes())).is_none());
    }
    for bad in [
        recent(0),
        recent(now() + 600),
        bookmark.replacen(BOOK, NIL, 1),
        bookmark.replace(
            &format!("\"bookmark\":\"{BOOK}\""),
            &format!("\"bookmark\":\"{NIL}\""),
        ),
        bookmark.replace(HANDLE, NIL),
        bookmark.replace("}", r#","path":"canary-secret.pdf"}"#),
        request.clone(),
    ] {
        assert!(send(RECENT, &frame(bad.as_bytes())).is_none());
    }
    let bytes = frame(request.as_bytes());
    for bad in [
        vec![0, 0],
        vec![0; 4],
        65537u32.to_be_bytes().to_vec(),
        frame(&[0xff]),
        bytes[..bytes.len() - 1].to_vec(),
        [bytes.clone(), vec![1]].concat(),
    ] {
        assert!(send(REQUEST, &bad).is_none());
    }
    for (flag, body, id) in [
        (REQUEST, request.clone(), ID),
        (RECENT, bookmark.clone(), BOOK),
    ] {
        let bytes = frame(body.as_bytes());
        let reply = format!(r#"{{"v":1,"request_id":"{id}","result":"Rejected"}}"#);
        assert_eq!(send(flag, &bytes).unwrap(), frame(reply.as_bytes()));
        assert!(send(flag, &bytes).is_none());
    }
    assert!(send(RECENT, &frame(bookmark.replacen(BOOK, ID, 1).as_bytes())).is_none());
    for (prefix, action) in [
        (
            "4",
            r#""kind":"Wake","change_seq":18446744073709551615"#.to_owned(),
        ),
        (
            "5",
            format!(r#""kind":"OpenRef","reference":"maktab://open/me-ksa/{ID}/{BOOK}""#),
        ),
        ("6", r#""k\u0069nd":"\u0053tatus""#.to_owned()),
    ] {
        let message = request
            .replace(ID, &ID.replacen('1', prefix, 1))
            .replace(r#""kind":"Status""#, &action);
        let mut body = message.into_bytes();
        if prefix == "6" {
            body.resize(65536, b' ');
        }
        let input = frame(&body);
        assert!(send(REQUEST, &input).is_some());
        assert!(send(REQUEST, &input).is_none());
    }
    let ledger = state.app().join("hub/replay.v1");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&ledger).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    fs::write(&ledger, b"broken").unwrap();
    assert!(send(REQUEST, &bytes).is_none());
    fs::write(&ledger, [0; 44]).unwrap();
    assert!(send(REQUEST, &bytes).is_none());
    let mut full = Vec::new();
    for index in 1..=4096 {
        full.extend_from_slice(format!("44444444-4444-4444-4444-{index:012x}").as_bytes());
        full.extend_from_slice(&(now() + 60).to_be_bytes());
    }
    fs::write(&ledger, &full).unwrap();
    assert!(send(REQUEST, &bytes).is_none());
    assert_eq!(fs::read(&ledger).unwrap(), full);
    full[36..44].copy_from_slice(&now().to_be_bytes());
    fs::write(&ledger, &full).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(state.app().join("hub/replay.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    assert!(send(REQUEST, &bytes).is_none());
    drop(lock);
    assert!(send(REQUEST, &bytes).is_some());
    assert_eq!(fs::metadata(&ledger).unwrap().len(), 4096 * 44);

    let logs = state.app().join("logs");
    let path = logs.join("hub.log");
    let events = fs::read_to_string(&path).unwrap();
    for event in [
        "hub.select",
        "hub.request",
        "hub.recent",
        "unavailable",
        "rejected",
    ] {
        assert!(events.contains(event));
    }
    for secret in ["canary", ID, BOOK, HANDLE, &*state.0.to_string_lossy()] {
        assert!(!events.contains(secret));
    }

    // A second rotation must replace the backup even on Windows.
    for marker in *b"ab" {
        let old = vec![marker; 1024 * 1024];
        fs::write(&path, &old).unwrap();
        assert!(send(SELECT, &[]).is_none());
        assert_eq!(fs::read(logs.join("hub.log.1")).unwrap(), old);
        let current = fs::read_to_string(&path).unwrap();
        assert!(current.len() < 1024 && current.contains("hub.select"));
    }
}
