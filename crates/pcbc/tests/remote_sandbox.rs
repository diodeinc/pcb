#![cfg(target_os = "linux")]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use httpmock::{HttpMockRequest, HttpMockResponse, prelude::*};
use pcb_test_utils::sandbox::Sandbox;
use serde_json::{Value, json};

#[test]
fn local_open_uses_the_selected_editor_even_with_a_companion_project() {
    let mut sandbox = Sandbox::new();
    let root = sandbox.root_path().to_owned();
    for (ext, variable) in [
        ("kicad_pro", "KICAD_MANAGER"),
        ("kicad_sch", "KICAD_EESCHEMA"),
        ("kicad_pcb", "KICAD_PCBNEW"),
    ] {
        let target = root.join("Main board").with_extension(ext);
        let editor = root.join(variable);
        write_script(
            &editor,
            "#!/bin/sh\n[ \"$#\" -eq 1 ] && printf '%s' \"$1\" > \"$0.opened\"\n",
        );
        sandbox.env(variable, editor.to_string_lossy());
        fs::write(&target, "").unwrap();
        sandbox
            .run("pcbc", ["open", target.to_str().unwrap()])
            .run()
            .unwrap();
        wait_for(variable, || {
            fs::read_to_string(editor.with_extension("opened"))
                .is_ok_and(|arg| arg == target.to_str().unwrap())
        });
    }
}

/// One whole editing session on the board: what is downloaded, what each kind
/// of local change does to the sandbox, and how the session ends.
#[test]
fn a_board_session_mirrors_every_edit_once_and_reports_the_editors_failure() {
    let mut remote = RemoteProject::start();
    let session = remote.open("board.kicad_pcb");
    let editor = remote.editor("pcbnew");
    assert_eq!(remote.launches(), [("pcbnew", session.file.clone())]);
    assert_eq!(files_under(&session.dir), project_files());
    assert!(session.dir.join("empty.pretty").is_dir());

    save(&session.dir, "board.kicad_pcb", "moved");
    save(&session.dir, "new sheets/amp.kicad_sch", "amplifier");
    fs::create_dir(session.dir.join("fresh.pretty")).unwrap();
    fs::remove_file(session.dir.join("sheets/old.kicad_sch")).unwrap();
    for ignored in [
        "notes.txt",
        "board.kicad_sch.tmp",
        "board.kicad_pcb.lck",
        "main-backups/board.kicad_pcb",
    ] {
        save(&session.dir, ignored, "local only");
    }
    wait_for("the edits to reach the sandbox", || {
        let state = remote.state();
        state.text("board.kicad_pcb") == "moved"
            && state.text("new sheets/amp.kicad_sch") == "amplifier"
            && state.dirs.contains("/layout/fresh.pretty")
            && !state.files.contains_key("/layout/sheets/old.kicad_sch")
    });
    assert!(remote.state().files.contains_key(LOCK));

    // The editor saves once more and exits while an upload is still running,
    // so only the final sync can pick that save up.
    let root = session.dir.display();
    editor.on_close(&format!(
        "printf closing > '{root}/s.tmp'; mv '{root}/s.tmp' '{root}/board.kicad_sch'; exit 3"
    ));
    remote.state().close_during_upload = Some(("/layout/sheets/power.kicad_sch", editor));
    save(&session.dir, "sheets/power.kicad_sch", "last sync");
    let (succeeded, output) = finish(session.process);
    assert!(!succeeded);
    assert!(output.contains("exited with exit status: 3"), "{output}");

    assert_eq!(session_state(&session.dir), "complete");
    let state = remote.state();
    assert_eq!(state.text("board.kicad_sch"), "closing");
    assert_eq!(
        sorted(&state.writes),
        [
            "/layout/board.kicad_pcb",
            "/layout/board.kicad_sch",
            "/layout/new sheets/amp.kicad_sch",
            "/layout/sheets/power.kicad_sch",
        ]
    );
    assert_eq!(
        sorted(&state.commands),
        [
            "mkdir -p -- '/layout/fresh.pretty'".to_owned(),
            format!("rm -f -- '{LOCK}'"),
            "rm -f -- '/layout/sheets/old.kicad_sch'".to_owned(),
        ]
    );
    assert_eq!((state.minted, state.leases.len()), (1, 1));
    assert_eq!(state.ignored_reads, [""; 0]);
}

/// The other targets share the board's sync. Theirs to get right are the
/// editor and still fetching the whole project, not just the file it opens.
#[test]
fn a_schematic_or_a_project_opens_in_its_own_editor_with_the_whole_project() {
    for (target, name, lock_stuck) in [
        ("board.kicad_sch", "eeschema", true),
        ("board.kicad_pro", "kicad", false),
    ] {
        let mut remote = RemoteProject::start();
        remote.state().refuse_release = lock_stuck;
        let session = remote.open(target);
        assert_eq!(remote.launches(), [(name, session.file.clone())]);
        assert_eq!(files_under(&session.dir), project_files());
        assert!(session.dir.join("empty.pretty").is_dir());

        save(&session.dir, "sheets/power.kicad_sch", "edited");
        remote.editor(name).close();
        let (succeeded, output) = finish(session.process);
        // A lock that cannot be released expires, which is no reason to fail.
        assert!(succeeded, "{output}");
        assert_eq!(output.contains("Sandbox lock not released"), lock_stuck);
        assert_eq!(session_state(&session.dir), "complete");

        let state = remote.state();
        assert_eq!(state.text("sheets/power.kicad_sch"), "edited");
        assert_eq!(state.writes, ["/layout/sheets/power.kicad_sch"]);
        assert_eq!(state.files.contains_key(LOCK), lock_stuck);
        assert_eq!((state.minted, state.leases.len()), (1, 1));
        assert_eq!(state.ignored_reads, [""; 0]);
    }
}

/// An outage must cost no edits: they stay in the open editor's files, and
/// resuming sends only what the sandbox lacks, and only over what it is known
/// to have had.
#[test]
fn an_interrupted_session_resumes_without_losing_or_overwriting_edits() {
    let mut remote = RemoteProject::start();
    let session = remote.open("board.kicad_pcb");
    let editor = remote.editor("pcbnew");
    let dir = session.dir.clone();
    // In upload order: one lands, one is refused as the outage starts and the
    // user gives up, and one is never sent.
    remote.state().fail_from = Some(("/layout/board.kicad_pro", remote.editor("pcbnew")));
    let edits = [
        ("board.kicad_pcb", "my board"),
        ("board.kicad_pro", "my settings"),
        ("sheets/power.kicad_sch", "my sheet"),
    ];
    for (path, contents) in edits {
        save(&dir, path, contents);
    }
    let (succeeded, output) = finish(session.process);
    assert!(!succeeded);
    let recovery = format!(
        "Local recovery file: {}",
        dir.join("board.kicad_pcb").display()
    );
    assert!(output.contains(&recovery), "{output}");
    assert!(output.contains("Sandbox sync stopped"), "{output}");
    assert_eq!(session_state(&dir), "recoverable");
    let assert_kept = |edits: [(&str, &str); 3]| {
        for (path, contents) in edits {
            assert_eq!(fs::read_to_string(dir.join(path)).unwrap(), contents);
        }
    };
    assert_kept(edits);
    assert!(editor.is_running());
    {
        let mut state = remote.state();
        assert_eq!(state.text("board.kicad_pcb"), "my board");
        assert_eq!(state.writes, ["/layout/board.kicad_pcb"]);
        assert_eq!(state.commands, [""; 0]);
        assert_eq!((state.minted, state.leases.len()), (1, 1));

        // The outage ends once the orphaned lease has expired. Meanwhile
        // someone else saved the board, dropped a sheet and added a footprint.
        state.down = false;
        let lock = String::from_utf8(state.files[LOCK].clone()).unwrap();
        let mut lock: Value = serde_json::from_str(&lock).unwrap();
        lock["expiresAt"] = json!("2020-01-01T00:00:00Z");
        state.put(LOCK, &lock.to_string());
        state.put("/layout/board.kicad_pcb", "their board");
        state.files.remove("/layout/sheets/old.kicad_sch");
        state.put("/layout/parts.pretty/theirs.kicad_mod", "footprint");
    }
    // The board's own upload was confirmed, so it takes a newer edit to clash.
    save(&dir, "board.kicad_pcb", "my newer board");
    let edits = [("board.kicad_pcb", "my newer board"), edits[1], edits[2]];

    let (succeeded, output) = finish(remote.spawn("board.kicad_pcb"));
    assert!(!succeeded);
    assert!(
        output.contains("Sync conflict at /layout/board.kicad_pcb"),
        "{output}"
    );
    assert_kept(edits);
    {
        let mut state = remote.state();
        assert_eq!(state.text("board.kicad_pcb"), "their board");
        assert_eq!(state.writes, ["/layout/board.kicad_pcb"]);
        assert_eq!(state.commands, [format!("rm -f -- '{LOCK}'")]);
        assert_eq!((state.minted, state.leases.len()), (2, 2));
        // They put the board back.
        state.put("/layout/board.kicad_pcb", "my board");
        state.writes.clear();
    }

    let resumed = remote.spawn("board.kicad_pcb");
    wait_for("the pending edits to reach the sandbox", || {
        let state = remote.state();
        edits
            .iter()
            .all(|(path, contents)| state.text(path) == *contents)
    });
    editor.close();
    let (succeeded, output) = finish(resumed);
    assert!(succeeded, "{output}");
    assert_eq!(session_state(&dir), "complete");
    let state = remote.state();
    assert_eq!(
        state.writes,
        edits.map(|(path, _)| format!("/layout/{path}"))
    );
    assert!(!state.files.contains_key("/layout/sheets/old.kicad_sch"));
    assert!(
        state
            .files
            .contains_key("/layout/parts.pretty/theirs.kicad_mod")
    );
    assert_eq!(
        state.commands,
        [(); 2].map(|()| format!("rm -f -- '{LOCK}'"))
    );
    assert_eq!((state.minted, state.leases.len()), (3, 3));
    drop(state);

    // Both resumes asked first and joined the editor already open.
    assert_eq!(remote.launches().len(), 1);
    let asked = fs::read_to_string(remote.sandbox.root_path().join("zenity.asked")).unwrap();
    assert_eq!(asked.matches("Resume Sync").count(), 2, "{asked}");
}

const LOCK: &str = "/home/sandbox/.diode/sandbox-lock.json";

/// What of [`RemoteProject::start`]'s sandbox belongs in a local copy.
fn project_files() -> BTreeSet<String> {
    [
        "board.kicad_pcb",
        "board.kicad_pro",
        "board.kicad_sch",
        "lib/parts.kicad_sym",
        "parts.pretty/R.kicad_mod",
        "sheets/old.kicad_sch",
        "sheets/power.kicad_sch",
        "sym-lib-table",
    ]
    .map(str::to_owned)
    .into()
}

/// The contents of a fake sandbox and what was asked of it. It enforces the
/// connection's headers and the lock file's preconditions itself.
#[derive(Default)]
struct RemoteState {
    files: BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
    /// Bumped by every write, which makes it an ETag.
    revision: u64,
    minted: usize,
    /// The lease IDs that held the lock, in turn.
    leases: Vec<String>,
    /// Paths written, the lock aside, and commands run, in order.
    writes: Vec<String>,
    commands: Vec<String>,
    /// Reads of what KiCad projects do not include.
    ignored_reads: Vec<String>,
    refuse_release: bool,
    /// On a write to this path, interrupt this editor's session and go down.
    fail_from: Option<(&'static str, Editor)>,
    down: bool,
    /// Answer a write to this path only once the editor has closed.
    close_during_upload: Option<(&'static str, Editor)>,
}

impl RemoteState {
    fn put(&mut self, path: &str, contents: &str) {
        self.revision += 1;
        self.files.insert(path.to_owned(), contents.into());
        for dir in Path::new(path).ancestors().skip(1) {
            self.dirs.insert(dir.to_str().unwrap().to_owned());
        }
    }

    fn text(&self, path: &str) -> &str {
        let contents = self.files.get(&format!("/layout/{path}"));
        contents.map_or("", |contents| std::str::from_utf8(contents).unwrap())
    }

    fn respond(&mut self, endpoint: &str, request: &HttpMockRequest) -> HttpMockResponse {
        let query = request.query_params();
        let path = query.iter().find(|(name, _)| name == "path");
        let path = path.map_or("", |(_, path)| path.as_str());
        let route = request.uri().path().to_owned();
        let body = request.body_ref();
        if route == "/sandboxes/s/fs/write"
            && let Some((_, editor)) = self.fail_from.take_if(|(on, _)| *on == path)
        {
            let session = &editor.opened()[0];
            let interrupt = Command::new("kill").args(["-INT", session]).status();
            assert!(interrupt.unwrap().success());
            self.down = true;
        }
        if self.down {
            return reply(503, "down");
        }
        if route == "/api/sandboxes/s/access-token" {
            self.minted += 1;
            let headers = json!({ "x-connection": "minted" });
            let http = json!({ "endpoint": endpoint, "headers": headers });
            return reply(200, json!({ "http": http }).to_string());
        }
        let headers = request.headers();
        let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
        if header("x-connection") != Some("minted") {
            return reply(401, "");
        }
        match route.strip_prefix("/sandboxes/s").unwrap() {
            "/fs/read" => self.read(path),
            "/fs/write" => {
                if path == LOCK {
                    let current = format!("\"{}\"", self.revision);
                    let held = self.files.contains_key(LOCK);
                    if (header("if-none-match") == Some("*")) == held
                        || (held && header("if-match") != Some(&current))
                    {
                        return reply(412, "");
                    }
                    let lock: Value = serde_json::from_slice(body).unwrap();
                    let lease = lock["leaseId"].as_str().unwrap();
                    if self.leases.last().is_none_or(|last| last != lease) {
                        self.leases.push(lease.to_owned());
                    }
                } else {
                    self.writes.push(path.to_owned());
                }
                self.put(path, std::str::from_utf8(body).unwrap());
                if let Some((_, editor)) = self.close_during_upload.take_if(|(on, _)| *on == path) {
                    editor.close();
                    wait_for("the editor to exit", || !editor.is_running());
                }
                self.tagged("{}")
            }
            "/exec" => {
                let request: Value = serde_json::from_slice(body).unwrap();
                let command = request["cmd"].as_str().unwrap();
                let command = command.rsplit_once(".err; ").unwrap().1;
                let (verb, path) = command.trim_end_matches('\'').split_once(" '").unwrap();
                if path == LOCK && self.refuse_release {
                    return reply(503, "down");
                }
                match verb {
                    "rm -f --" => drop(self.files.remove(path)),
                    "mkdir -p --" => drop(self.dirs.insert(path.to_owned())),
                    _ => panic!("unexpected command: {command}"),
                }
                self.commands.push(command.to_owned());
                let created = HttpMockResponse::builder().status(201);
                created.header("Location", "/exec/e").build()
            }
            "/exec/e" => reply(
                200,
                r#"{"state": "exited", "durationMs": 1, "exitCode": 0, "timedOut": false}"#,
            ),
            // No command left any output.
            "/fs/stat" => reply(404, ""),
            other => panic!("unexpected request: {other}"),
        }
    }

    fn read(&mut self, path: &str) -> HttpMockResponse {
        if ["notes.txt", ".tmp", ".lck", "-backups"]
            .iter()
            .any(|ignored| path.contains(ignored))
        {
            self.ignored_reads.push(path.to_owned());
        }
        if let Some(contents) = self.files.get(path) {
            return self.tagged(contents.clone());
        }
        if !self.dirs.contains(path) {
            return reply(404, "");
        }
        let entry = |child: &String, kind| {
            let name = Path::new(child).strip_prefix(path).ok()?.to_str()?;
            (!name.is_empty() && !name.contains('/')).then(
                || json!({ "name": name, "path": child, "type": kind, "size": 0, "mode": "0644" }),
            )
        };
        let files = self.files.keys().filter_map(|file| entry(file, "file"));
        let dirs = self.dirs.iter().filter_map(|dir| entry(dir, "directory"));
        let entries = files.chain(dirs).collect::<Vec<_>>();
        reply(200, json!({ "path": path, "entries": entries }).to_string())
    }

    fn tagged(&self, body: impl Into<Vec<u8>>) -> HttpMockResponse {
        let etag = format!("\"{}\"", self.revision);
        let response = HttpMockResponse::builder().status(200);
        response.header("ETag", etag).body(body.into()).build()
    }
}

fn reply(status: u16, body: impl Into<Vec<u8>>) -> HttpMockResponse {
    HttpMockResponse::builder()
        .status(status)
        .body(body.into())
        .build()
}

/// A sandbox with a KiCad project in `/layout`, and stand-ins for the editors
/// and the dialog that `pcbc open` runs.
struct RemoteProject {
    sandbox: Sandbox,
    server: MockServer,
    state: Arc<Mutex<RemoteState>>,
}

struct Session {
    process: thread::JoinHandle<Output>,
    file: PathBuf,
    dir: PathBuf,
}

impl RemoteProject {
    fn start() -> Self {
        let mut state = RemoteState::default();
        for file in project_files() {
            state.put(&format!("/layout/{file}"), "original");
        }
        for ignored in [
            "notes.txt",
            "board.kicad_sch.tmp",
            "board.kicad_pcb.lck",
            "board-backups/board.kicad_pcb",
        ] {
            state.put(&format!("/layout/{ignored}"), "not KiCad's");
        }
        state.dirs.insert("/layout/empty.pretty".to_owned());

        let state = Arc::new(Mutex::new(state));
        let server = MockServer::start();
        let endpoint = format!("{}/sandboxes/s", server.base_url());
        let shared = state.clone();
        server.mock(|when, then| {
            when.is_true(|_| true);
            then.respond_with(move |request| shared.lock().unwrap().respond(&endpoint, request));
        });

        let mut sandbox = Sandbox::new();
        let root = sandbox.root_path().to_owned();
        for (variable, editor) in [
            ("KICAD_PCBNEW", "pcbnew"),
            ("KICAD_EESCHEMA", "eeschema"),
            ("KICAD_MANAGER", "kicad"),
        ] {
            write_script(
                &root.join(editor),
                "#!/bin/sh\n\
                 printf '%s\\n' $PPID $$ \"$#\" \"$1\" > \"$0.tmp\"\n\
                 cat \"$0.tmp\" >> \"$0.opened\"\n\
                 while [ -e \"$0\" ] && [ ! -e \"$0.close\" ]; do sleep 0.02; done\n\
                 . \"$0.on_close\"\n",
            );
            fs::write(root.join(editor).with_extension("on_close"), "").unwrap();
            sandbox.env(variable, root.join(editor).to_string_lossy());
        }
        write_script(
            &root.join("zenity"),
            "#!/bin/sh\necho \"$@\" >> \"$0.asked\"\n",
        );
        let path = std::env::var("PATH").unwrap();
        sandbox
            .env("PATH", format!("{}:{path}", root.display()))
            .env("PCB_URL_LAUNCHER", "1")
            .env("DIODE_API_AUTH", "none")
            .env("NO_PROXY", "127.0.0.1,localhost");
        Self {
            sandbox,
            server,
            state,
        }
    }

    fn state(&self) -> MutexGuard<'_, RemoteState> {
        self.state.lock().unwrap()
    }

    fn editor(&self, name: &str) -> Editor {
        Editor(self.sandbox.root_path().join(name))
    }

    /// Every editor started, with the only argument it was given.
    fn launches(&self) -> Vec<(&'static str, PathBuf)> {
        let mut launches = Vec::new();
        for name in ["pcbnew", "eeschema", "kicad"] {
            for launch in self.editor(name).opened().chunks(4) {
                assert_eq!(launch[2], "1", "{launch:?}");
                launches.push((name, PathBuf::from(&launch[3])));
            }
        }
        launches
    }

    fn spawn(&mut self, target: &str) -> thread::JoinHandle<Output> {
        let address = self.server.address();
        let uri = format!("diode://{address}/sandboxes/s/fs/read?path=/layout/{target}");
        let command = self.sandbox.run("pcbc", ["open", &uri]);
        let command = command.stderr_to_stdout().stdout_capture().unchecked();
        thread::spawn(move || command.run().unwrap())
    }

    /// Open `target` and wait for an editor.
    fn open(&mut self, target: &str) -> Session {
        let process = self.spawn(target);
        wait_for("an editor", || {
            assert!(!process.is_finished(), "pcbc opened no editor");
            !self.launches().is_empty()
        });
        let file = self.launches().remove(0).1;
        assert!(file.ends_with(target), "{}", file.display());
        let dir = file.parent().unwrap().to_owned();
        Session { process, file, dir }
    }
}

/// Whether a command succeeded once it ended, and all it printed.
fn finish(command: thread::JoinHandle<Output>) -> (bool, String) {
    wait_for("pcbc to exit", || command.is_finished());
    let output = command.join().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    (output.status.success(), text)
}

/// A stand-in editor, by the path of its script.
struct Editor(PathBuf);

impl Editor {
    /// Of each launch: the parent process, its own, how many arguments it was
    /// given and the first.
    fn opened(&self) -> Vec<String> {
        let opened = fs::read_to_string(self.0.with_extension("opened")).unwrap_or_default();
        opened.lines().map(str::to_owned).collect()
    }

    /// Have the editor run `script` when it is closed.
    fn on_close(&self, script: &str) {
        fs::write(self.0.with_extension("on_close"), script).unwrap();
    }

    fn close(&self) {
        fs::write(self.0.with_extension("close"), "").unwrap();
    }

    /// A process nobody has waited for yet has still exited.
    fn is_running(&self) -> bool {
        let stat = fs::read_to_string(format!("/proc/{}/stat", self.opened()[1]));
        stat.is_ok_and(|stat| !stat.contains(") Z "))
    }
}

/// Save as KiCad does: write a temporary file, then rename it.
fn save(dir: &Path, path: &str, contents: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let temporary = path.with_extension("saving.tmp");
    fs::write(&temporary, contents).unwrap();
    fs::rename(temporary, path).unwrap();
}

/// Every file under `dir` but the session's own record.
fn files_under(dir: &Path) -> BTreeSet<String> {
    let mut files = BTreeSet::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(dir).unwrap().to_str().unwrap();
            // The record is replaced through a temporary directory, which can
            // vanish before it is read.
            if relative == MANIFEST || relative.starts_with(".atomicwrite") {
                continue;
            }
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(relative.to_owned());
            }
        }
    }
    files
}

const MANIFEST: &str = ".pcb-sync-session.json";

fn session_state(dir: &Path) -> String {
    let manifest = fs::read_to_string(dir.join(MANIFEST)).unwrap();
    let manifest: Value = serde_json::from_str(&manifest).unwrap();
    manifest["state"].as_str().unwrap().to_owned()
}

fn sorted(items: &[String]) -> Vec<String> {
    let mut items = items.to_vec();
    items.sort();
    items
}

fn write_script(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn wait_for(description: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
