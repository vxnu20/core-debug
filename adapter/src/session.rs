//! The debug session: translates DAP requests into GDB/MI commands and manages
//! the GDB server (OpenOCD) and GDB child processes.

use crate::dap;
use crate::mi::{self, quote, str_of, Record};
use crate::svd;
use crate::Input;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

const MI_TIMEOUT: Duration = Duration::from_secs(120);
const SERVER_START_TIMEOUT: Duration = Duration::from_secs(20);
const HALT_TIMEOUT: Duration = Duration::from_secs(5);
/// DAP frame ids encode `thread * FRAME_STRIDE + level`.
const FRAME_STRIDE: i64 = 100_000;
const MAX_CHILDREN: usize = 1000;
const SERVER_LOG_LINES: usize = 40;

#[derive(Debug, Clone, Default)]
struct Config {
    attach: bool,
    executable: Option<String>,
    cwd: PathBuf,
    gdb_path: String,
    debugger_args: Vec<String>,
    servertype: String,
    server_path: String,
    server_args: Vec<String>,
    config_files: Vec<String>,
    search_dirs: Vec<String>,
    openocd_commands: Vec<String>,
    gdb_target: Option<String>,
    run_to_entry: Option<String>,
    break_after_reset: bool,
    pre_commands: Vec<String>,
    override_commands: Option<Vec<String>>,
    post_commands: Vec<String>,
    override_restart: Option<Vec<String>>,
    post_restart: Vec<String>,
    svd_file: Option<PathBuf>,
}

fn str_list(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => vec![],
    }
}

fn opt_list(v: &Value) -> Option<Vec<String>> {
    (!v.is_null()).then(|| str_list(v))
}

impl Config {
    fn from_args(args: &Value, attach: bool) -> Result<Self, String> {
        let s = |k: &str| args.get(k).and_then(|v| v.as_str()).map(String::from);
        let cwd = s("cwd")
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let resolve = |p: String| -> String {
            let path = Path::new(&p);
            if path.is_absolute() { p } else { cwd.join(path).to_string_lossy().into_owned() }
        };

        let executable = s("executable").or_else(|| s("program")).map(resolve);
        if !attach && executable.is_none() {
            return Err("`executable` is required: the path to your firmware ELF file".into());
        }
        if let Some(exe) = &executable {
            if !Path::new(exe).exists() {
                return Err(format!("Executable not found: {exe}. Build your firmware first."));
            }
        }

        let servertype = s("servertype").unwrap_or_else(|| "openocd".into());
        let (pre, over, post) = if attach {
            ("preAttachCommands", "overrideAttachCommands", "postAttachCommands")
        } else {
            ("preLaunchCommands", "overrideLaunchCommands", "postLaunchCommands")
        };
        let null = Value::Null;
        let get = |k: &str| args.get(k).unwrap_or(&null);

        Ok(Config {
            attach,
            executable,
            gdb_path: s("gdbPath").unwrap_or_else(|| "arm-none-eabi-gdb".into()),
            debugger_args: str_list(get("debuggerArgs")),
            server_path: s("serverpath").unwrap_or_else(|| "openocd".into()),
            server_args: str_list(get("serverArgs")),
            config_files: str_list(get("configFiles")),
            search_dirs: str_list(get("searchDir")),
            openocd_commands: str_list(get("openOCDLaunchCommands")),
            gdb_target: s("gdbTarget"),
            run_to_entry: s("runToEntryPoint").filter(|e| !e.is_empty()),
            break_after_reset: get("breakAfterReset").as_bool().unwrap_or(false),
            pre_commands: str_list(get(pre)),
            override_commands: opt_list(get(over)),
            post_commands: str_list(get(post)),
            override_restart: opt_list(get("overrideRestartCommands")),
            post_restart: str_list(get("postRestartCommands")),
            svd_file: s("svdFile").filter(|f| !f.is_empty()).map(|f| PathBuf::from(resolve(f))),
            servertype,
            cwd,
        })
    }
}

#[derive(Debug, Clone)]
enum VarRef {
    Locals { thread: i64, level: i64 },
    Registers { thread: i64, level: i64 },
    VarObj(String),
    Peripherals,
    Peripheral(usize),
    PeripheralRegister { peripheral: usize, register: usize, value: u64 },
}

enum SvdState {
    NotConfigured,
    Loaded(Rc<svd::Device>),
    Failed,
}

pub struct Session<W: Write> {
    tx: Sender<Input>,
    rx: Receiver<Input>,
    out: W,
    seq: i64,
    deferred: VecDeque<Input>,
    config: Config,

    gdb: Option<Child>,
    gdb_in: Option<ChildStdin>,
    gdb_alive: bool,
    server: Option<Child>,
    server_log: VecDeque<String>,
    next_token: u64,

    running: bool,
    suppress_stops: bool,
    last_thread: i64,
    capture: Option<String>,
    last_cli: String,

    var_refs: HashMap<i64, VarRef>,
    next_ref: i64,
    varobjs: Vec<String>,
    register_names: Option<Vec<String>>,
    source_bps: HashMap<String, Vec<String>>,
    function_bps: Vec<String>,
    svd: SvdState,

    terminated_sent: bool,
    exit: bool,
}

impl<W: Write> Session<W> {
    pub fn new(tx: Sender<Input>, rx: Receiver<Input>, out: W) -> Self {
        Session {
            tx,
            rx,
            out,
            seq: 0,
            deferred: VecDeque::new(),
            config: Config::default(),
            gdb: None,
            gdb_in: None,
            gdb_alive: false,
            server: None,
            server_log: VecDeque::new(),
            next_token: 1,
            running: false,
            suppress_stops: true,
            last_thread: 1,
            capture: None,
            last_cli: String::new(),
            var_refs: HashMap::new(),
            next_ref: 1,
            varobjs: Vec::new(),
            register_names: None,
            source_bps: HashMap::new(),
            function_bps: Vec::new(),
            svd: SvdState::NotConfigured,
            terminated_sent: false,
            exit: false,
        }
    }

    pub fn run(&mut self) {
        while !self.exit {
            let input = match self.deferred.pop_front() {
                Some(i) => i,
                None => match self.rx.recv() {
                    Ok(i) => i,
                    Err(_) => break,
                },
            };
            match input {
                Input::Client(msg) => self.handle_client(msg),
                Input::ClientClosed => break,
                Input::Gdb(line) => {
                    self.handle_gdb_line(&line);
                }
                Input::GdbStderr(line) => self.output("stderr", &format!("{line}\n")),
                Input::GdbExited => {
                    self.gdb_alive = false;
                    self.output("console", "GDB exited.\n");
                    self.send_terminated();
                }
                Input::Server(line) => self.server_line(line),
                Input::ServerExited => {
                    if self.server.is_some() {
                        self.output("console", "GDB server exited.\n");
                        self.server = None;
                        self.send_terminated();
                    }
                }
            }
        }
        self.end_session();
    }

    // ----------------------------------------------------------------- DAP out

    fn send(&mut self, mut msg: Value) {
        self.seq += 1;
        msg["seq"] = json!(self.seq);
        // If the client is gone there is nothing useful left to do with the error.
        let _ = dap::write_message(&mut self.out, &msg);
    }

    fn event(&mut self, event: &str, body: Value) {
        let mut msg = json!({"type": "event", "event": event});
        if !body.is_null() {
            msg["body"] = body;
        }
        self.send(msg);
    }

    fn output(&mut self, category: &str, text: &str) {
        self.event("output", json!({"category": category, "output": text}));
    }

    fn respond(&mut self, req: &Value, result: Result<Value, String>) {
        let mut msg = json!({
            "type": "response",
            "request_seq": req["seq"],
            "command": req["command"],
        });
        match result {
            Ok(body) => {
                msg["success"] = json!(true);
                if !body.is_null() {
                    msg["body"] = body;
                }
            }
            Err(message) => {
                msg["success"] = json!(false);
                msg["message"] = json!(message);
                msg["body"] = json!({"error": {"id": 1, "format": message, "showUser": true}});
            }
        }
        self.send(msg);
    }

    fn send_terminated(&mut self) {
        if !self.terminated_sent {
            self.terminated_sent = true;
            self.event("terminated", Value::Null);
        }
    }

    fn emit_stopped(&mut self, reason: &str, thread: i64, description: Option<&str>) {
        let mut body = json!({"reason": reason, "threadId": thread, "allThreadsStopped": true});
        if let Some(d) = description {
            body["description"] = json!(d);
            body["text"] = json!(d);
        }
        self.event("stopped", body);
    }

    // ------------------------------------------------------------- DAP in

    fn handle_client(&mut self, req: Value) {
        if req["type"] != "request" {
            return;
        }
        let command = req["command"].as_str().unwrap_or("").to_string();
        let args = req.get("arguments").cloned().unwrap_or(Value::Null);

        let result = match command.as_str() {
            "initialize" => Ok(capabilities()),
            "launch" | "attach" => {
                let r = self.launch(&args, command == "attach");
                if r.is_err() {
                    self.end_session();
                }
                r
            }
            "configurationDone" => {
                self.respond(&req, Ok(Value::Null));
                self.start_target(true);
                return;
            }
            "restart" => {
                let r = self.reset_target();
                let ok = r.is_ok();
                self.respond(&req, r);
                if ok {
                    self.start_target(false);
                }
                return;
            }
            "disconnect" | "terminate" => {
                self.end_session();
                self.respond(&req, Ok(Value::Null));
                if command == "terminate" {
                    self.send_terminated();
                } else {
                    self.exit = true;
                }
                return;
            }
            "setBreakpoints" => self.with_halted(|s| s.set_breakpoints(&args)),
            "setFunctionBreakpoints" => self.with_halted(|s| s.set_function_breakpoints(&args)),
            "setExceptionBreakpoints" => Ok(Value::Null),
            "threads" => self.threads(),
            "stackTrace" => self.stack_trace(&args),
            "scopes" => self.scopes(&args),
            "variables" => self.variables(&args),
            "evaluate" => self.evaluate(&args),
            "readMemory" => self.read_memory(&args),
            "continue" => self
                .exec("-exec-continue")
                .map(|_| json!({"allThreadsContinued": true})),
            "next" | "stepIn" | "stepOut" => self.step(&command, &args),
            "pause" => self.require_gdb().and_then(|_| self.mi("-exec-interrupt")).map(|_| Value::Null),
            other => Err(format!("Unsupported request: {other}")),
        };
        self.respond(&req, result);
    }

    // ---------------------------------------------------------- launch / attach

    fn launch(&mut self, args: &Value, attach: bool) -> Result<Value, String> {
        self.config = Config::from_args(args, attach)?;
        self.suppress_stops = true;

        let (target, extended) = match self.config.servertype.as_str() {
            "openocd" => {
                let port = free_port()?;
                self.start_openocd(port)?;
                (format!("localhost:{port}"), true)
            }
            "external" => (
                self.config
                    .gdb_target
                    .clone()
                    .ok_or("`gdbTarget` (e.g. \"localhost:2331\") is required when servertype is \"external\"")?,
                false,
            ),
            other => {
                return Err(format!(
                    "Unsupported servertype `{other}`: use \"openocd\" or \"external\""
                ))
            }
        };

        self.start_gdb()?;
        for cmd in [
            "-gdb-set mi-async on",
            "-gdb-set pagination off",
            "-gdb-set confirm off",
            "-gdb-set breakpoint pending on",
        ] {
            self.mi(cmd)?;
        }
        if let Some(exe) = self.config.executable.clone() {
            self.mi(&format!("-file-exec-and-symbols {}", quote(&exe)))?;
        }
        for cmd in self.config.pre_commands.clone() {
            self.user_command(&cmd)?;
        }

        let mode = if extended { "extended-remote" } else { "remote" };
        self.output("console", &format!("Connecting GDB to {target}\n"));
        self.mi(&format!("-target-select {mode} {target}"))?;

        match self.config.override_commands.clone() {
            Some(cmds) => {
                for cmd in cmds {
                    self.user_command(&cmd)?;
                }
            }
            None if !attach => {
                self.reset_halt();
                self.output("console", "Loading program...\n");
                let r = self.mi("-target-download")?;
                if let Some(size) = str_of(&r, "load-size") {
                    self.output("console", &format!("Loaded {size} bytes.\n"));
                }
                self.reset_halt();
            }
            None => {}
        }
        for cmd in self.config.post_commands.clone() {
            self.user_command(&cmd)?;
        }

        self.running = false;
        self.event("initialized", Value::Null);
        Ok(Value::Null)
    }

    /// Reset and halt the core, then make GDB forget its cached registers.
    fn reset_halt(&mut self) {
        if let Err(e) = self.cli("monitor reset halt") {
            self.output("console", &format!("warning: `monitor reset halt` failed: {e}\n"));
        }
        let _ = self.cli("maintenance flush register-cache");
    }

    fn reset_target(&mut self) -> Result<Value, String> {
        self.require_gdb()?;
        self.suppress_stops = true;
        if self.running {
            self.halt()?;
        }
        self.drop_varobjs();
        match self.config.override_restart.clone() {
            Some(cmds) => {
                for cmd in cmds {
                    self.user_command(&cmd)?;
                }
            }
            None => self.reset_halt(),
        }
        for cmd in self.config.post_restart.clone() {
            self.user_command(&cmd)?;
        }
        Ok(Value::Null)
    }

    /// Called after configurationDone (and after a reset): run to the entry
    /// point, keep running, or report the halted target to the client.
    fn start_target(&mut self, initial: bool) {
        if self.gdb.is_none() {
            return;
        }
        self.suppress_stops = false;
        if initial && self.config.attach {
            let thread = self.current_thread();
            self.emit_stopped("pause", thread, Some("Attached"));
            return;
        }
        if let Some(entry) = self.config.run_to_entry.clone() {
            if let Err(e) = self.mi(&format!("-break-insert -t {}", quote(&entry))) {
                self.output("console", &format!("warning: could not break at `{entry}`: {e}\n"));
            }
        } else if self.config.break_after_reset {
            let thread = self.current_thread();
            self.emit_stopped("entry", thread, Some("Halted after reset"));
            return;
        }
        if let Err(e) = self.exec("-exec-continue") {
            self.output("console", &format!("Failed to start target: {e}\n"));
            let thread = self.current_thread();
            self.emit_stopped("pause", thread, None);
        }
    }

    fn end_session(&mut self) {
        if self.gdb.is_some() && self.gdb_alive {
            if self.running {
                let _ = self.halt();
            }
            let _ = self.mi_timeout("-target-detach", Duration::from_secs(3));
            let _ = self.send_mi("-gdb-exit");
        }
        if let Some(mut gdb) = self.gdb.take() {
            wait_or_kill(&mut gdb, Duration::from_secs(2));
        }
        self.gdb_in = None;
        self.gdb_alive = false;
        if let Some(mut server) = self.server.take() {
            let _ = server.kill();
            let _ = server.wait();
        }
    }

    // --------------------------------------------------------------- processes

    fn start_openocd(&mut self, port: u16) -> Result<(), String> {
        let c = self.config.clone();
        if c.config_files.is_empty() && c.server_args.is_empty() && c.openocd_commands.is_empty() {
            return Err("`configFiles` is empty: list your OpenOCD config files, e.g. \
                        [\"interface/stlink.cfg\", \"target/stm32f4x.cfg\"]"
                .into());
        }
        let mut args: Vec<String> = Vec::new();
        for dir in &c.search_dirs {
            args.extend(["-s".into(), dir.clone()]);
        }
        args.extend([
            "-c".into(),
            format!("gdb_port {port}"),
            "-c".into(),
            "tcl_port disabled".into(),
            "-c".into(),
            "telnet_port disabled".into(),
        ]);
        for file in &c.config_files {
            args.extend(["-f".into(), file.clone()]);
        }
        for cmd in &c.openocd_commands {
            args.extend(["-c".into(), cmd.clone()]);
        }
        args.extend(c.server_args.iter().cloned());

        self.output(
            "console",
            &format!("Starting {} {}\n", c.server_path, shell_join(&args)),
        );
        let mut child = Command::new(&c.server_path)
            .args(&args)
            .current_dir(&c.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to start `{}`: {e}", c.server_path))?;
        spawn_lines(child.stdout.take().unwrap(), self.tx.clone(), Input::Server, None);
        spawn_lines(
            child.stderr.take().unwrap(),
            self.tx.clone(),
            Input::Server,
            Some(Input::ServerExited),
        );
        self.server = Some(child);

        let ready = format!("port {port} for gdb connections");
        let deadline = Instant::now() + SERVER_START_TIMEOUT;
        loop {
            match self.recv(deadline) {
                Ok(Input::Server(line)) => {
                    let found = line.contains(&ready);
                    self.server_line(line);
                    if found {
                        return Ok(());
                    }
                }
                Ok(Input::ServerExited) => {
                    self.server = None;
                    let errors: Vec<_> =
                        self.server_log.iter().filter(|l| l.contains("Error")).cloned().collect();
                    let detail = if errors.is_empty() {
                        self.server_log.iter().cloned().collect::<Vec<_>>()
                    } else {
                        errors
                    };
                    return Err(format!(
                        "OpenOCD exited during startup (is the probe connected?):\n{}",
                        detail.join("\n")
                    ));
                }
                Ok(other) => self.background(other)?,
                Err(_) => return Err("Timed out waiting for OpenOCD to accept GDB connections".into()),
            }
        }
    }

    fn start_gdb(&mut self) -> Result<(), String> {
        let c = self.config.clone();
        let mut child = Command::new(&c.gdb_path)
            .args(["--interpreter=mi3", "-q", "--nx"])
            .args(&c.debugger_args)
            .current_dir(&c.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to start GDB `{}`: {e}", c.gdb_path))?;
        spawn_lines(child.stdout.take().unwrap(), self.tx.clone(), Input::Gdb, Some(Input::GdbExited));
        spawn_lines(child.stderr.take().unwrap(), self.tx.clone(), Input::GdbStderr, None);
        self.gdb_in = child.stdin.take();
        self.gdb = Some(child);
        self.gdb_alive = true;
        Ok(())
    }

    fn server_line(&mut self, line: String) {
        self.output("console", &format!("[{}] {line}\n", self.config.servertype));
        self.server_log.push_back(line);
        while self.server_log.len() > SERVER_LOG_LINES {
            self.server_log.pop_front();
        }
    }

    // ------------------------------------------------------------------ GDB/MI

    fn require_gdb(&self) -> Result<(), String> {
        if self.gdb_alive { Ok(()) } else { Err("No debug session is running".into()) }
    }

    fn send_mi(&mut self, cmd: &str) -> Result<u64, String> {
        self.require_gdb()?;
        let token = self.next_token;
        self.next_token += 1;
        let stdin = self.gdb_in.as_mut().ok_or("GDB is not running")?;
        writeln!(stdin, "{token}{cmd}")
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("Failed to write to GDB: {e}"))?;
        Ok(token)
    }

    fn mi(&mut self, cmd: &str) -> Result<Value, String> {
        self.mi_timeout(cmd, MI_TIMEOUT)
    }

    /// Send an MI command and pump events until its result record arrives.
    fn mi_timeout(&mut self, cmd: &str, timeout: Duration) -> Result<Value, String> {
        let token = self.send_mi(cmd)?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.recv(deadline)? {
                Input::Gdb(line) => {
                    if let Some((t, class, results)) = self.handle_gdb_line(&line) {
                        if t == Some(token) {
                            return if class == "error" {
                                Err(str_of(&results, "msg").unwrap_or("GDB error").to_string())
                            } else {
                                Ok(results)
                            };
                        }
                    }
                }
                other => self.background(other)?,
            }
        }
    }

    fn cli(&mut self, cmd: &str) -> Result<Value, String> {
        self.last_cli = cmd.to_string();
        self.mi(&format!("-interpreter-exec console {}", quote(cmd)))
    }

    /// Run a user-supplied command: MI if it starts with '-', else a CLI command.
    fn user_command(&mut self, cmd: &str) -> Result<Value, String> {
        if cmd.starts_with('-') {
            self.mi(cmd)
        } else {
            self.cli(cmd).map_err(|e| format!("`{cmd}` failed: {e}"))
        }
    }

    /// Resume the target with an MI exec command.
    fn exec(&mut self, cmd: &str) -> Result<Value, String> {
        self.require_gdb()?;
        self.drop_varobjs();
        self.mi(cmd)
    }

    fn halt(&mut self) -> Result<(), String> {
        self.mi("-exec-interrupt")?;
        let deadline = Instant::now() + HALT_TIMEOUT;
        while self.running {
            match self.recv(deadline)? {
                Input::Gdb(line) => {
                    self.handle_gdb_line(&line);
                }
                other => self.background(other)?,
            }
        }
        Ok(())
    }

    /// GDB can only touch breakpoints while the target is halted (all-stop
    /// mode), so briefly interrupt a running target, like cortex-debug does.
    fn with_halted(&mut self, f: impl FnOnce(&mut Self) -> Result<Value, String>) -> Result<Value, String> {
        if !self.gdb_alive || !self.running {
            return f(self);
        }
        let prev = self.suppress_stops;
        self.suppress_stops = true;
        // Swallow the "Program received signal SIGINT" chatter of the internal halt.
        let prev_capture = self.capture.replace(String::new());
        let result = self.halt().and_then(|_| f(self));
        let _ = self.mi("-exec-continue");
        self.capture = prev_capture;
        self.suppress_stops = prev;
        result
    }

    fn recv(&mut self, deadline: Instant) -> Result<Input, String> {
        let timeout = deadline.saturating_duration_since(Instant::now());
        self.rx.recv_timeout(timeout).map_err(|e| match e {
            RecvTimeoutError::Timeout => "Timed out waiting for GDB".to_string(),
            RecvTimeoutError::Disconnected => "Internal channel closed".to_string(),
        })
    }

    /// Handle an input that arrived while waiting for something else.
    fn background(&mut self, input: Input) -> Result<(), String> {
        match input {
            Input::Gdb(line) => {
                self.handle_gdb_line(&line);
            }
            Input::GdbStderr(line) => self.output("stderr", &format!("{line}\n")),
            Input::Server(line) => self.server_line(line),
            Input::GdbExited => {
                self.gdb_alive = false;
                self.deferred.push_back(Input::GdbExited);
                return Err("GDB exited unexpectedly".into());
            }
            other => self.deferred.push_back(other),
        }
        Ok(())
    }

    /// Process one line of GDB output. Returns result records to the caller.
    fn handle_gdb_line(&mut self, line: &str) -> Option<(Option<u64>, String, Value)> {
        match mi::parse_line(line) {
            Record::Result { token, class, results } => return Some((token, class, results)),
            Record::Exec { class, results } => match class.as_str() {
                "stopped" => self.on_stopped(&results),
                "running" => {
                    self.running = true;
                    self.var_refs.clear();
                    if !self.suppress_stops {
                        let thread = self.last_thread;
                        self.event("continued", json!({"threadId": thread, "allThreadsContinued": true}));
                    }
                }
                _ => {}
            },
            Record::Console(text) => match &mut self.capture {
                Some(buf) => buf.push_str(&text),
                None => self.output("console", &text),
            },
            Record::Target(text) => self.output("stdout", &text),
            Record::Log(text) => {
                if self.capture.is_none() && text.trim_end() != self.last_cli {
                    self.output("console", &text);
                }
            }
            Record::Notify { .. } | Record::Other(_) => {}
        }
        None
    }

    fn on_stopped(&mut self, r: &Value) {
        self.running = false;
        self.var_refs.clear();
        let thread = str_of(r, "thread-id")
            .and_then(|t| t.parse().ok())
            .unwrap_or(self.last_thread);
        self.last_thread = thread;

        let reason = str_of(r, "reason").unwrap_or("");
        if reason.starts_with("exited") {
            let code = str_of(r, "exit-code")
                .and_then(|c| i64::from_str_radix(c, 8).ok())
                .unwrap_or(0);
            self.event("exited", json!({"exitCode": code}));
            self.send_terminated();
            return;
        }
        if self.suppress_stops {
            return;
        }
        let signal = str_of(r, "signal-name").unwrap_or("");
        let (dap_reason, description) = match reason {
            "breakpoint-hit" => ("breakpoint", None),
            "watchpoint-trigger" | "read-watchpoint-trigger" | "access-watchpoint-trigger" => {
                ("data breakpoint", None)
            }
            "end-stepping-range" | "function-finished" | "location-reached" => ("step", None),
            "signal-received" if matches!(signal, "SIGINT" | "SIGTRAP" | "0") => ("pause", None),
            "signal-received" => (
                "exception",
                Some(str_of(r, "signal-meaning").unwrap_or(signal).to_string()),
            ),
            _ => ("pause", None),
        };
        self.emit_stopped(dap_reason, thread, description.as_deref());
    }

    fn current_thread(&mut self) -> i64 {
        self.mi("-thread-info")
            .ok()
            .and_then(|r| {
                str_of(&r, "current-thread-id")
                    .or_else(|| r["threads"].get(0).and_then(|t| str_of(t, "id")))
                    .and_then(|id| id.parse().ok())
            })
            .unwrap_or(self.last_thread)
    }

    // ------------------------------------------------------------- breakpoints

    fn set_breakpoints(&mut self, args: &Value) -> Result<Value, String> {
        let path = args["source"]["path"]
            .as_str()
            .ok_or("setBreakpoints requires source.path")?
            .to_string();
        if let Some(old) = self.source_bps.remove(&path) {
            if !old.is_empty() && self.gdb_alive {
                let _ = self.mi(&format!("-break-delete {}", old.join(" ")));
            }
        }
        let requested = args["breakpoints"].as_array().cloned().unwrap_or_default();
        let mut ids = Vec::new();
        let mut results = Vec::new();
        for bp in requested {
            let line = bp["line"].as_i64().unwrap_or(0);
            let location = format!("{path}:{line}");
            let cmd = break_insert_cmd(&bp, &location);
            results.push(self.insert_breakpoint(&cmd, line, &mut ids));
        }
        self.source_bps.insert(path, ids);
        Ok(json!({"breakpoints": results}))
    }

    fn set_function_breakpoints(&mut self, args: &Value) -> Result<Value, String> {
        let old = std::mem::take(&mut self.function_bps);
        if !old.is_empty() && self.gdb_alive {
            let _ = self.mi(&format!("-break-delete {}", old.join(" ")));
        }
        let requested = args["breakpoints"].as_array().cloned().unwrap_or_default();
        let mut ids = Vec::new();
        let mut results = Vec::new();
        for bp in requested {
            let name = bp["name"].as_str().unwrap_or("");
            let cmd = break_insert_cmd(&bp, name);
            results.push(self.insert_breakpoint(&cmd, 0, &mut ids));
        }
        self.function_bps = ids;
        Ok(json!({"breakpoints": results}))
    }

    fn insert_breakpoint(&mut self, cmd: &str, line: i64, ids: &mut Vec<String>) -> Value {
        if !self.gdb_alive {
            return json!({"verified": false, "line": line, "message": "Debugger not started"});
        }
        match self.mi(cmd) {
            Ok(r) => {
                let b = &r["bkpt"];
                let number = str_of(b, "number").unwrap_or("").to_string();
                let pending = str_of(b, "addr") == Some("<PENDING>") || b.get("pending").is_some();
                let actual_line = str_of(b, "line")
                    .or_else(|| b["locations"].get(0).and_then(|l| str_of(l, "line")))
                    .and_then(|l| l.parse::<i64>().ok())
                    .unwrap_or(line);
                let mut out = json!({"verified": !pending, "line": actual_line});
                if let Ok(id) = number.parse::<i64>() {
                    out["id"] = json!(id);
                }
                if !number.is_empty() {
                    ids.push(number);
                }
                out
            }
            Err(e) => json!({"verified": false, "line": line, "message": e}),
        }
    }

    // ------------------------------------------------------- threads / frames

    fn threads(&mut self) -> Result<Value, String> {
        self.require_gdb()?;
        let threads = self
            .mi("-thread-info")
            .ok()
            .and_then(|r| r["threads"].as_array().cloned())
            .unwrap_or_default();
        let mut list: Vec<Value> = threads
            .iter()
            .filter_map(|t| {
                let id: i64 = str_of(t, "id")?.parse().ok()?;
                let name = str_of(t, "name")
                    .or_else(|| str_of(t, "details"))
                    .or_else(|| str_of(t, "target-id"))
                    .unwrap_or("Thread");
                Some(json!({"id": id, "name": name}))
            })
            .collect();
        if list.is_empty() {
            list.push(json!({"id": self.last_thread, "name": "Core"}));
        }
        Ok(json!({"threads": list}))
    }

    fn stack_trace(&mut self, args: &Value) -> Result<Value, String> {
        self.require_gdb()?;
        let thread = args["threadId"].as_i64().unwrap_or(self.last_thread);
        let start = args["startFrame"].as_i64().unwrap_or(0).max(0);
        let levels = args["levels"].as_i64().filter(|&l| l > 0).unwrap_or(64);
        let r = self.mi(&format!(
            "-stack-list-frames --thread {thread} {start} {}",
            start + levels - 1
        ))?;
        let frames: Vec<Value> = r["stack"]
            .as_array()
            .map(|a| a.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|f| {
                let level: i64 = str_of(f, "level").and_then(|l| l.parse().ok()).unwrap_or(0);
                let addr = str_of(f, "addr").unwrap_or("");
                let name = str_of(f, "func").unwrap_or(addr);
                let mut frame = json!({
                    "id": thread * FRAME_STRIDE + level,
                    "name": name,
                    "line": str_of(f, "line").and_then(|l| l.parse::<i64>().ok()).unwrap_or(0),
                    "column": 1,
                });
                if !addr.is_empty() {
                    frame["instructionPointerReference"] = json!(addr);
                }
                if let Some(full) = str_of(f, "fullname") {
                    let short = str_of(f, "file").unwrap_or(full);
                    let base = Path::new(short)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| short.to_string());
                    frame["source"] = json!({"name": base, "path": full});
                } else {
                    frame["presentationHint"] = json!("subtle");
                }
                frame
            })
            .collect();
        Ok(json!({"stackFrames": frames}))
    }

    fn scopes(&mut self, args: &Value) -> Result<Value, String> {
        let frame = args["frameId"].as_i64().ok_or("scopes requires frameId")?;
        let (thread, level) = (frame / FRAME_STRIDE, frame % FRAME_STRIDE);
        let locals = self.new_ref(VarRef::Locals { thread, level });
        let regs = self.new_ref(VarRef::Registers { thread, level });
        let mut scopes = vec![
            json!({"name": "Locals", "presentationHint": "locals", "variablesReference": locals, "expensive": false}),
            json!({"name": "Registers", "presentationHint": "registers", "variablesReference": regs, "expensive": true}),
        ];
        // Peripheral registers are global, so they only belong on the top frame.
        if level == 0 && self.svd_device().is_some() {
            let peripherals = self.new_ref(VarRef::Peripherals);
            scopes.push(json!({"name": "Peripherals", "variablesReference": peripherals, "expensive": true}));
        }
        Ok(json!({"scopes": scopes}))
    }

    // -------------------------------------------------------------------- SVD

    /// Load the SVD file the first time it is needed.
    fn svd_device(&mut self) -> Option<Rc<svd::Device>> {
        match &self.svd {
            SvdState::Loaded(device) => return Some(device.clone()),
            SvdState::Failed => return None,
            SvdState::NotConfigured => {}
        }
        let path = self.config.svd_file.clone()?;
        match svd::load(&path) {
            Ok(device) => {
                let device = Rc::new(device);
                let count: usize = device.peripherals.iter().map(|p| p.registers.len()).sum();
                self.output(
                    "console",
                    &format!(
                        "Loaded SVD: {} peripherals, {count} registers\n",
                        device.peripherals.len()
                    ),
                );
                self.svd = SvdState::Loaded(device.clone());
                Some(device)
            }
            Err(e) => {
                self.output("console", &format!("warning: {e}\n"));
                self.svd = SvdState::Failed;
                None
            }
        }
    }

    fn read_register(&mut self, device: &svd::Device, reg: &svd::Register) -> Result<u64, String> {
        let r = self.mi(&format!(
            "-data-read-memory-bytes 0x{:X} {}",
            reg.address,
            reg.bytes()
        ))?;
        let block = r["memory"].get(0).ok_or("no data returned")?;
        let bytes = decode_hex(str_of(block, "contents").unwrap_or(""));
        if bytes.len() < reg.bytes() as usize {
            return Err("short read".into());
        }
        Ok(svd::value_from_bytes(&bytes, device.big_endian))
    }

    fn peripheral_variables(&mut self, var_ref: VarRef) -> Result<Vec<Value>, String> {
        let device = self.svd_device().ok_or("No SVD file loaded")?;
        Ok(match var_ref {
            VarRef::Peripherals => device
                .peripherals
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let reference = if p.registers.is_empty() {
                        0
                    } else {
                        self.new_ref(VarRef::Peripheral(i))
                    };
                    json!({
                        "name": p.name,
                        "value": format!("0x{:08X}", p.base),
                        "variablesReference": reference,
                        "memoryReference": format!("0x{:X}", p.base),
                    })
                })
                .collect(),
            VarRef::Peripheral(peripheral) => {
                let p = device.peripherals.get(peripheral).ok_or("Unknown peripheral")?;
                let mut vars = Vec::with_capacity(p.registers.len());
                for (register, reg) in p.registers.iter().enumerate() {
                    let (value, reference) = if !reg.readable {
                        ("<write-only>".to_string(), 0)
                    } else if reg.read_side_effects {
                        // e.g. a UART data register: reading it would eat a byte.
                        ("<not read: reading has side effects>".to_string(), 0)
                    } else {
                        match self.read_register(&device, reg) {
                            Ok(v) if reg.fields.is_empty() => (reg.format_value(v), 0),
                            Ok(v) => (
                                reg.format_value(v),
                                self.new_ref(VarRef::PeripheralRegister { peripheral, register, value: v }),
                            ),
                            Err(e) => (format!("<unreadable: {e}>"), 0),
                        }
                    };
                    vars.push(json!({
                        "name": reg.name,
                        "value": value,
                        "type": format!("u{} @ 0x{:08X}", reg.size, reg.address),
                        "variablesReference": reference,
                        "memoryReference": format!("0x{:X}", reg.address),
                    }));
                }
                vars
            }
            VarRef::PeripheralRegister { peripheral, register, value } => {
                let reg = device
                    .peripherals
                    .get(peripheral)
                    .and_then(|p| p.registers.get(register))
                    .ok_or("Unknown register")?;
                reg.fields
                    .iter()
                    .map(|f| {
                        let shown = if f.readable { f.format_value(value) } else { "<write-only>".into() };
                        json!({"name": f.label(), "value": shown, "variablesReference": 0})
                    })
                    .collect()
            }
            _ => Vec::new(),
        })
    }

    // --------------------------------------------------------------- variables

    fn new_ref(&mut self, r: VarRef) -> i64 {
        let id = self.next_ref;
        self.next_ref += 1;
        self.var_refs.insert(id, r);
        id
    }

    fn drop_varobjs(&mut self) {
        self.var_refs.clear();
        for name in std::mem::take(&mut self.varobjs) {
            let _ = self.mi(&format!("-var-delete {name}"));
        }
    }

    fn variables(&mut self, args: &Value) -> Result<Value, String> {
        self.require_gdb()?;
        let reference = args["variablesReference"].as_i64().unwrap_or(0);
        let var_ref = self
            .var_refs
            .get(&reference)
            .cloned()
            .ok_or("Variable reference is no longer valid")?;
        let vars: Vec<Value> = match var_ref {
            VarRef::Locals { thread, level } => {
                let r = self.mi(&format!(
                    "-stack-list-variables --thread {thread} --frame {level} --no-values"
                ))?;
                let names: Vec<String> = r["variables"]
                    .as_array()
                    .map(|a| a.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|v| str_of(v, "name").map(String::from))
                    .collect();
                names
                    .iter()
                    .map(|name| {
                        self.create_varobj(Some((thread, level)), name)
                            .unwrap_or_else(|e| json!({"name": name, "value": format!("<{e}>"), "variablesReference": 0}))
                    })
                    .collect()
            }
            VarRef::Registers { thread, level } => {
                let names = self.register_names()?;
                let r = self.mi(&format!(
                    "-data-list-register-values --thread {thread} --frame {level} x"
                ))?;
                r["register-values"]
                    .as_array()
                    .map(|a| a.as_slice())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|rv| {
                        let n: usize = str_of(rv, "number")?.parse().ok()?;
                        let name = names.get(n).filter(|s| !s.is_empty())?;
                        Some(json!({
                            "name": name,
                            "value": str_of(rv, "value").unwrap_or(""),
                            "variablesReference": 0,
                        }))
                    })
                    .collect()
            }
            VarRef::VarObj(name) => {
                let r = self.mi(&format!(
                    "-var-list-children --all-values {} 0 {MAX_CHILDREN}",
                    quote(&name)
                ))?;
                let children = r["children"].as_array().cloned().unwrap_or_default();
                children
                    .iter()
                    .map(|c| {
                        let label = str_of(c, "exp").unwrap_or("?").to_string();
                        self.varobj_to_variable(&label, c)
                    })
                    .collect()
            }
            other => self.peripheral_variables(other)?,
        };
        Ok(json!({"variables": vars}))
    }

    fn create_varobj(&mut self, frame: Option<(i64, i64)>, expr: &str) -> Result<Value, String> {
        let prefix = frame
            .map(|(t, l)| format!("--thread {t} --frame {l} "))
            .unwrap_or_default();
        let r = self.mi(&format!("-var-create {prefix}- * {}", quote(expr)))?;
        if let Some(name) = str_of(&r, "name") {
            self.varobjs.push(name.to_string());
        }
        Ok(self.varobj_to_variable(expr, &r))
    }

    fn varobj_to_variable(&mut self, label: &str, v: &Value) -> Value {
        let numchild: i64 = str_of(v, "numchild").and_then(|n| n.parse().ok()).unwrap_or(0);
        let dynamic = str_of(v, "dynamic") == Some("1") && str_of(v, "has_more") == Some("1");
        let reference = match str_of(v, "name") {
            Some(name) if numchild > 0 || dynamic => self.new_ref(VarRef::VarObj(name.to_string())),
            _ => 0,
        };
        let value = str_of(v, "value").unwrap_or("").to_string();
        let mut out = json!({
            "name": label,
            "value": value,
            "variablesReference": reference,
        });
        if let Some(ty) = str_of(v, "type") {
            out["type"] = json!(ty);
        }
        if let Some(addr) = value.split_whitespace().next().filter(|w| w.starts_with("0x")) {
            out["memoryReference"] = json!(addr);
        }
        out
    }

    fn register_names(&mut self) -> Result<Vec<String>, String> {
        if let Some(names) = &self.register_names {
            return Ok(names.clone());
        }
        let r = self.mi("-data-list-register-names")?;
        let names: Vec<String> = r["register-names"]
            .as_array()
            .map(|a| a.iter().map(|n| n.as_str().unwrap_or("").to_string()).collect())
            .unwrap_or_default();
        self.register_names = Some(names.clone());
        Ok(names)
    }

    // ---------------------------------------------------- evaluate / memory

    fn evaluate(&mut self, args: &Value) -> Result<Value, String> {
        self.require_gdb()?;
        let expr = args["expression"].as_str().ok_or("evaluate requires expression")?;
        let frame = args["frameId"]
            .as_i64()
            .map(|id| (id / FRAME_STRIDE, id % FRAME_STRIDE));

        if args["context"].as_str() == Some("repl") {
            let text = self.repl(expr, frame)?;
            return Ok(json!({"result": text, "variablesReference": 0}));
        }

        let v = self.create_varobj(frame, expr)?;
        let mut body = json!({
            "result": v["value"],
            "variablesReference": v["variablesReference"],
        });
        for key in ["type", "memoryReference"] {
            if let Some(x) = v.get(key) {
                body[key] = x.clone();
            }
        }
        Ok(body)
    }

    /// Debug-console input: MI commands start with '-', everything else is a
    /// GDB CLI command (`monitor reset`, `info registers`, `x/4x 0x20000000`...).
    fn repl(&mut self, expr: &str, frame: Option<(i64, i64)>) -> Result<String, String> {
        let expr = expr.trim();
        if expr.starts_with('-') {
            return self.mi(expr).map(|r| r.to_string());
        }
        let prefix = frame
            .filter(|_| !self.running)
            .map(|(t, l)| format!("--thread {t} --frame {l} "))
            .unwrap_or_default();
        self.last_cli = expr.to_string();
        self.capture = Some(String::new());
        let result = self.mi(&format!("-interpreter-exec {prefix}console {}", quote(expr)));
        let captured = self.capture.take().unwrap_or_default();
        match result {
            Ok(_) => Ok(captured.trim_end().to_string()),
            Err(e) if captured.is_empty() => Err(e),
            Err(e) => Err(format!("{}\n{e}", captured.trim_end())),
        }
    }

    fn read_memory(&mut self, args: &Value) -> Result<Value, String> {
        self.require_gdb()?;
        let address = args["memoryReference"].as_str().ok_or("readMemory requires memoryReference")?;
        let offset = args["offset"].as_i64().unwrap_or(0);
        let count = args["count"].as_i64().unwrap_or(0);
        if count <= 0 {
            return Ok(json!({"address": address, "data": ""}));
        }
        let r = self.mi(&format!(
            "-data-read-memory-bytes -o {offset} {} {count}",
            quote(address)
        ));
        let blocks = match r {
            Ok(r) => r["memory"].as_array().cloned().unwrap_or_default(),
            Err(_) => vec![],
        };
        let Some(first) = blocks.first() else {
            return Ok(json!({"address": address, "unreadableBytes": count}));
        };
        let start = str_of(first, "begin").unwrap_or(address).to_string();
        let mut bytes = Vec::new();
        let mut expected_next = parse_addr(&start);
        for block in &blocks {
            let begin = str_of(block, "begin").and_then(parse_addr);
            if begin != expected_next {
                break;
            }
            let data = decode_hex(str_of(block, "contents").unwrap_or(""));
            expected_next = begin.map(|b| b + data.len() as u64);
            bytes.extend(data);
        }
        let unreadable = (count - bytes.len() as i64).max(0);
        Ok(json!({"address": start, "data": base64(&bytes), "unreadableBytes": unreadable}))
    }

    fn step(&mut self, command: &str, args: &Value) -> Result<Value, String> {
        let thread = args["threadId"].as_i64().unwrap_or(self.last_thread);
        let instruction = args["granularity"].as_str() == Some("instruction");
        let cmd = match (command, instruction) {
            ("next", false) => "-exec-next",
            ("next", true) => "-exec-next-instruction",
            ("stepIn", false) => "-exec-step",
            ("stepIn", true) => "-exec-step-instruction",
            _ => "-exec-finish",
        };
        self.exec(&format!("{cmd} --thread {thread}")).map(|_| Value::Null)
    }
}

fn capabilities() -> Value {
    json!({
        "supportsConfigurationDoneRequest": true,
        "supportsFunctionBreakpoints": true,
        "supportsConditionalBreakpoints": true,
        "supportsHitConditionalBreakpoints": true,
        "supportsEvaluateForHovers": true,
        "supportsRestartRequest": true,
        "supportsReadMemoryRequest": true,
        "supportsSteppingGranularity": true,
        "supportsTerminateRequest": true,
    })
}

fn break_insert_cmd(bp: &Value, location: &str) -> String {
    let mut cmd = String::from("-break-insert -f");
    if let Some(cond) = bp["condition"].as_str().filter(|c| !c.trim().is_empty()) {
        cmd.push_str(&format!(" -c {}", quote(cond)));
    }
    if let Some(n) = bp["hitCondition"].as_str().and_then(|h| h.trim().parse::<i64>().ok()) {
        if n > 1 {
            cmd.push_str(&format!(" -i {}", n - 1));
        }
    }
    cmd.push(' ');
    cmd.push_str(&quote(location));
    cmd
}

fn spawn_lines<R: Read + Send + 'static>(
    reader: R,
    tx: Sender<Input>,
    wrap: fn(String) -> Input,
    on_eof: Option<Input>,
) {
    thread::spawn(move || {
        let reader = BufReader::new(reader);
        for line in reader.split(b'\n') {
            let Ok(line) = line else { break };
            let line = String::from_utf8_lossy(&line).trim_end_matches('\r').to_string();
            if tx.send(wrap(line)).is_err() {
                return;
            }
        }
        if let Some(input) = on_eof {
            let _ = tx.send(input);
        }
    });
}

fn wait_or_kill(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn free_port() -> Result<u16, String> {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| format!("Could not find a free TCP port: {e}"))
}

fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a.clone() })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_addr(s: &str) -> Option<u64> {
    let s = s.trim();
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

fn decode_hex(s: &str) -> Vec<u8> {
    s.as_bytes()
        .chunks(2)
        .filter_map(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok())
        .collect()
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn hex_and_addr() {
        assert_eq!(decode_hex("00ff10"), vec![0, 255, 16]);
        assert_eq!(parse_addr("0x20000000"), Some(0x2000_0000));
    }

    #[test]
    fn break_cmd() {
        let bp = json!({"line": 10, "condition": "i == 3", "hitCondition": "5"});
        assert_eq!(
            break_insert_cmd(&bp, "/a b/main.c:10"),
            r#"-break-insert -f -c "i == 3" -i 4 "/a b/main.c:10""#
        );
    }
}
