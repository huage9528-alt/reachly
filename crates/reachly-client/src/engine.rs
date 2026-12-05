//! 引擎子进程的启动、事件转写与停止（M6 spec §6）。
//!
//! 外壳与引擎是同一个 `Reachly.exe`：无参 = 外壳，[`RealHost::spawn`] 以
//! `--engine <agent|controller>` 拉起隐藏的引擎子进程（spec §3 的进程模型）。父子之间只有
//! 三根管道：
//!
//! - stdin：`password <digits>\n`（仅控端）与 `stop\n`；
//! - stdout：一行一条 `evt ...`，由 [`reachly_engine_events::EngineEvent::parse`] 解析；
//! - stderr：引擎的 tracing 日志，逐行转写进 `<log_dir>/<role>.log`。
//!
//! # 线程
//!
//! 每次 [`RealHost::spawn`] 起三个线程：stdout 读、stderr 读、子进程收尸。stdout 线程只把
//! 能解析的事件送进通道，**无法解析的行直接丢弃**——它们可能含人类可读文案甚至密码，逐行
//! 记日志既拖慢热路径又会把密码写进文件（spec §6.2）。stderr 线程每行 append 一次；每次启动
//! 打开日志时若文件已超过 2 MiB，先把它改名成 `.1`（覆盖旧的 `.1`）。
//!
//! # 为什么不直接 `Child::wait()`
//!
//! `Child::wait()` 需要独占 `Child`，进程句柄会连同 `kill()` 的能力一起被锁在等待线程里，
//! 于是 `stop` 的超时升级永远无法执行。因此等待线程在共享句柄上按 [`WAIT_POLL`] 轮询
//! `try_wait()`：语义与 `wait()` 相同（只发一次 [`EngineSignal::Exited`]），同时把句柄留给
//! `stop` 做 `kill()`。
//!
//! [`Supervisor`] 是外壳唯一需要认识的类型：它只依赖 [`EngineHost`] trait，测试里用
//! `FakeHost` 驱动，不启动真实进程。

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use reachly_engine_events::EngineEvent;

/// 单个引擎日志文件在启动时允许的最大字节数；超过就轮转到 `.1`。
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

/// 等待线程检查子进程是否退出的间隔。
const WAIT_POLL: Duration = Duration::from_millis(20);

/// `CREATE_NO_WINDOW`：引擎子进程不闪控制台窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 引擎角色；同时决定 `--engine` 的取值与日志文件名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 被控端引擎：采集本机、等待对端连接。
    Agent,
    /// 控端引擎：连接目标并打开视频窗口。
    Controller,
}

impl Role {
    /// 命令行与日志文件名使用的稳定小写键：`--engine <key>`、`<key>.log`。
    pub fn key(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Controller => "controller",
        }
    }
}

/// 引擎子进程送回外壳的一条信号。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineSignal {
    /// 一条可解析的 `evt ...` 事件。
    Event(EngineEvent),
    /// 子进程已退出，携带退出码。
    Exited(i32),
}

/// [`Supervisor::stop`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// 引擎在超时内自行退出（`stop` 后正常收尾）。
    Exited(i32),
    /// 超时未退出，已强杀。
    Killed,
    /// 本来就没有存活的引擎。
    NotRunning,
}

/// 引擎进程的抽象：真实实现是 [`RealHost`]，测试用 `FakeHost`。
pub trait EngineHost {
    /// 启动一个引擎子进程；失败返回可直接展示给用户的错误文案。
    fn spawn(&mut self, role: Role, args: &[String]) -> Result<(), String>;
    /// 向引擎 stdin 写一行（如 `password 73912054\n`、`stop\n`）。
    fn write(&mut self, line: &str) -> Result<(), String>;
    /// 取走当前积压的全部信号（不阻塞）。
    fn drain(&mut self) -> Vec<EngineSignal>;
    /// 请求优雅退出，超时后强杀。
    fn stop(&mut self, timeout: Duration) -> StopOutcome;
    /// 是否有存活的引擎子进程。
    fn running(&self) -> bool;
}

/// 真实进程实现：`exe --engine <role> <args...>`。
pub struct RealHost {
    exe: PathBuf,
    log_dir: PathBuf,
    child: Arc<Mutex<Option<Child>>>,
    stdin: Option<ChildStdin>,
    signals: Receiver<EngineSignal>,
    pending: Vec<EngineSignal>,
}

impl RealHost {
    /// `exe` 通常是 `std::env::current_exe()`；`log_dir` 是 `config::logs_dir()`。
    pub fn new(exe: PathBuf, log_dir: PathBuf) -> Self {
        // 通道在每次 spawn 时重建；未启动时保持一个空通道，让 drain/stop 也有定义。
        let (_sender, signals) = mpsc::channel();
        Self {
            exe,
            log_dir,
            child: Arc::new(Mutex::new(None)),
            stdin: None,
            signals,
            pending: Vec::new(),
        }
    }

    /// 超时后的升级路径：kill 子进程并收尸，丢弃与这次超时竞争的 `Exited`。
    fn kill_child(&mut self) -> StopOutcome {
        {
            let mut guard = lock(&self.child);
            if let Some(child) = guard.as_mut() {
                let _ = child.kill();
                // kill 之后 wait 立即返回；即使 kill 报错（进程刚好已退出）也不会阻塞。
                let _ = child.wait();
            }
            *guard = None;
        }
        // 等待线程若已先一步收尸，`Exited` 可能已经入队；这次 stop 已按 Killed 报告，
        // 丢掉它避免外壳收到第二次退出。事件仍留给 `drain`，不丢。
        for signal in self.signals.try_iter() {
            if let EngineSignal::Event(event) = signal {
                self.pending.push(EngineSignal::Event(event));
            }
        }
        StopOutcome::Killed
    }
}

impl EngineHost for RealHost {
    fn spawn(&mut self, role: Role, args: &[String]) -> Result<(), String> {
        use std::os::windows::process::CommandExt;

        if self.running() {
            return Err("an engine is already running".to_owned());
        }

        let mut command = Command::new(&self.exe);
        command.arg("--engine").arg(role.key());
        command.args(args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.creation_flags(CREATE_NO_WINDOW);

        let mut child = command
            .spawn()
            .map_err(|error| format!("cannot start the {} engine: {error}", role.key()))?;

        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            terminate(&mut child);
            return Err("the engine pipes are unavailable".to_owned());
        };

        let (sender, signals) = mpsc::channel();

        if let Err(error) = thread::Builder::new()
            .name("engine-stdout".to_owned())
            .spawn({
                let sender = sender.clone();
                move || read_stdout(stdout, sender)
            })
        {
            terminate(&mut child);
            return Err(format!("cannot start the engine stdout reader: {error}"));
        }

        let log_dir = self.log_dir.clone();
        if let Err(error) = thread::Builder::new()
            .name("engine-stderr".to_owned())
            .spawn(move || relay_stderr(stderr, &log_dir, role))
        {
            terminate(&mut child);
            return Err(format!("cannot start the engine log writer: {error}"));
        }

        let cell = Arc::new(Mutex::new(Some(child)));
        if let Err(error) = thread::Builder::new()
            .name("engine-wait".to_owned())
            .spawn({
                let cell = Arc::clone(&cell);
                let sender = sender.clone();
                move || wait_for_exit(cell, sender)
            })
        {
            if let Some(mut child) = lock(&cell).take() {
                terminate(&mut child);
            }
            return Err(format!("cannot start the engine waiter: {error}"));
        }

        self.child = cell;
        self.stdin = Some(stdin);
        self.signals = signals;
        self.pending.clear();
        Ok(())
    }

    fn write(&mut self, line: &str) -> Result<(), String> {
        if !self.running() {
            return Err("the engine is not running".to_owned());
        }
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("the engine stdin is unavailable".to_owned());
        };
        stdin
            .write_all(line.as_bytes())
            .map_err(|error| error.to_string())?;
        stdin.flush().map_err(|error| error.to_string())
    }

    fn drain(&mut self) -> Vec<EngineSignal> {
        let mut signals = std::mem::take(&mut self.pending);
        signals.extend(self.signals.try_iter());
        signals
    }

    fn stop(&mut self, timeout: Duration) -> StopOutcome {
        if !self.running() {
            return StopOutcome::NotRunning;
        }
        // 管道已断只说明引擎正在退出；继续等 `Exited` 才是准的。
        let _ = self.write("stop\n");

        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.signals.recv_timeout(remaining) {
                Ok(EngineSignal::Exited(code)) => return StopOutcome::Exited(code),
                // 退出前的事件不能丢：先攒起来，drain 会把它们交出去。
                Ok(signal) => self.pending.push(signal),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
        self.kill_child()
    }

    fn running(&self) -> bool {
        lock(&self.child).is_some()
    }
}

/// 外壳侧的监督器：记录当前角色，把调用转给 [`EngineHost`]。
pub struct Supervisor {
    host: Box<dyn EngineHost>,
    role: Option<Role>,
}

impl Supervisor {
    /// 包装一个 host（生产环境是 [`RealHost`]，测试里是 `FakeHost`）。
    pub fn new(host: Box<dyn EngineHost>) -> Self {
        Self { host, role: None }
    }

    /// 启动引擎；成功后才记录角色，失败则保持「未启动」。
    pub fn start(&mut self, role: Role, args: &[String]) -> Result<(), String> {
        self.host.spawn(role, args)?;
        self.role = Some(role);
        Ok(())
    }

    /// 向当前引擎写一行（控端密码走这里，不进命令行）。
    pub fn write(&mut self, line: &str) -> Result<(), String> {
        self.host.write(line)
    }

    /// 取走全部积压信号，供 50 ms 轮询的外壳事件循环消费。
    pub fn drain(&mut self) -> Vec<EngineSignal> {
        self.host.drain()
    }

    /// 请求优雅退出并在超时后强杀。
    pub fn stop(&mut self, timeout: Duration) -> StopOutcome {
        self.host.stop(timeout)
    }

    /// 最近一次成功启动的角色；从未启动时为 `None`。
    pub fn role(&self) -> Option<Role> {
        self.role
    }

    /// 是否有存活的引擎。
    pub fn running(&self) -> bool {
        self.host.running()
    }
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn lock(cell: &Mutex<Option<Child>>) -> MutexGuard<'_, Option<Child>> {
    cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// stdout 读线程：按行解析 `evt ...`，无法解析的行直接丢弃。
fn read_stdout(stdout: ChildStdout, sender: Sender<EngineSignal>) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let text = line.trim_end_matches(is_line_ending);
                if let Some(event) = EngineEvent::parse(text)
                    && sender.send(EngineSignal::Event(event)).is_err()
                {
                    // 外壳已经丢弃监督器，读线程没有继续存在的理由。
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// stderr 读线程：逐行 append 到 `<log_dir>/<role>.log`，所有文件错误都只影响日志本身。
fn relay_stderr(stderr: ChildStderr, log_dir: &Path, role: Role) {
    // 打不开日志也必须继续排空管道：stderr 管道填满会把引擎的日志线程堵死。
    let mut log = open_log(log_dir, role);
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(file) = log.as_mut() {
                    let text = line.trim_end_matches(is_line_ending);
                    if writeln!(file, "{text}").is_err() {
                        // 磁盘满/句柄失效后就别再写了，但读线程照旧排空管道。
                        log = None;
                    }
                }
            }
            Err(_) => break,
        }
    }
}

/// 等待线程：轮询 `try_wait()`，进程退出时发一次 `Exited`（见模块文档）。
fn wait_for_exit(cell: Arc<Mutex<Option<Child>>>, sender: Sender<EngineSignal>) {
    loop {
        let exited = {
            let mut guard = lock(&cell);
            let code = match guard.as_mut() {
                // `stop` 已经接管并 kill/收尸了子进程；没有可报告的东西。
                None => return,
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
                    Ok(None) => None,
                    // 收尸失败时也要让外壳知道引擎没了，避免界面永远停在运行态。
                    Err(_) => Some(-1),
                },
            };
            if let Some(code) = code {
                *guard = None;
                // 在锁内发送：stop 超时后拿锁 flush 通道，能稳定看到这条信号。
                let _ = sender.send(EngineSignal::Exited(code));
            }
            code.is_some()
        };
        if exited {
            return;
        }
        thread::sleep(WAIT_POLL);
    }
}

/// 打开引擎日志；目录缺失时创建，超过 2 MiB 时先轮转。
fn open_log(log_dir: &Path, role: Role) -> Option<File> {
    let _ = std::fs::create_dir_all(log_dir);
    let path = log_dir.join(format!("{}.log", role.key()));
    rotate_log(&path);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// 若日志已超过 [`MAX_LOG_BYTES`]，把它改名成 `.1`（覆盖旧的 `.1`）。
fn rotate_log(path: &Path) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if metadata.len() <= MAX_LOG_BYTES {
        return;
    }
    let mut rotated = path.as_os_str().to_owned();
    rotated.push(".1");
    let rotated = PathBuf::from(rotated);
    // Windows 的 rename 不覆盖已存在的目标，必须先删掉旧的 `.1`。
    let _ = std::fs::remove_file(&rotated);
    let _ = std::fs::rename(path, rotated);
}

fn is_line_ending(character: char) -> bool {
    character == '\n' || character == '\r'
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use reachly_engine_events::{EngineEvent, ErrorCode};

    use super::{
        EngineHost, EngineSignal, MAX_LOG_BYTES, RealHost, Role, StopOutcome, Supervisor, open_log,
    };

    struct FakeHost {
        writes: Arc<Mutex<Vec<String>>>,
        scripted: Vec<EngineSignal>,
        stop_outcome: StopOutcome,
        spawn_error: Option<String>,
        running: bool,
    }

    impl FakeHost {
        fn new(
            writes: Arc<Mutex<Vec<String>>>,
            scripted: Vec<EngineSignal>,
            stop_outcome: StopOutcome,
        ) -> Self {
            Self {
                writes,
                scripted,
                stop_outcome,
                spawn_error: None,
                running: false,
            }
        }

        fn failing(mut self, error: &str) -> Self {
            self.spawn_error = Some(error.to_owned());
            self
        }
    }

    impl EngineHost for FakeHost {
        fn spawn(&mut self, role: Role, args: &[String]) -> Result<(), String> {
            if let Some(error) = &self.spawn_error {
                return Err(error.clone());
            }
            self.writes.lock().expect("writes").push(format!(
                "spawn {} {}",
                role.key(),
                args.join(" ")
            ));
            self.running = true;
            Ok(())
        }

        fn write(&mut self, line: &str) -> Result<(), String> {
            self.writes.lock().expect("writes").push(line.to_owned());
            Ok(())
        }

        fn drain(&mut self) -> Vec<EngineSignal> {
            std::mem::take(&mut self.scripted)
        }

        fn stop(&mut self, _timeout: Duration) -> StopOutcome {
            // 与 RealHost 一样，停止的第一步是把 `stop\n` 写进 stdin。
            self.writes
                .lock()
                .expect("writes")
                .push("stop\n".to_owned());
            self.running = false;
            self.stop_outcome
        }

        fn running(&self) -> bool {
            self.running
        }
    }

    #[test]
    fn draining_forwards_scripted_events_in_order() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let host = FakeHost::new(
            Arc::clone(&writes),
            vec![
                EngineSignal::Event(EngineEvent::Waiting),
                EngineSignal::Event(EngineEvent::Fatal {
                    code: ErrorCode::Auth,
                }),
                EngineSignal::Exited(1),
            ],
            StopOutcome::NotRunning,
        );
        let mut supervisor = Supervisor::new(Box::new(host));
        supervisor.start(Role::Agent, &[]).expect("start");
        assert_eq!(
            supervisor.drain(),
            vec![
                EngineSignal::Event(EngineEvent::Waiting),
                EngineSignal::Event(EngineEvent::Fatal {
                    code: ErrorCode::Auth
                }),
                EngineSignal::Exited(1),
            ]
        );
        assert!(
            supervisor.drain().is_empty(),
            "a drained queue must stay empty"
        );
    }

    #[test]
    fn stop_writes_the_control_line_and_reports_the_outcome() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let host = FakeHost::new(Arc::clone(&writes), vec![], StopOutcome::Exited(0));
        let mut supervisor = Supervisor::new(Box::new(host));
        supervisor.start(Role::Agent, &[]).expect("start");
        assert_eq!(
            supervisor.stop(Duration::from_secs(1)),
            StopOutcome::Exited(0)
        );
        assert!(
            writes
                .lock()
                .expect("writes")
                .iter()
                .any(|line| line == "stop\n")
        );
    }

    #[test]
    fn a_timeout_is_reported_as_killed() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let host = FakeHost::new(Arc::clone(&writes), vec![], StopOutcome::Killed);
        let mut supervisor = Supervisor::new(Box::new(host));
        supervisor.start(Role::Agent, &[]).expect("start");
        assert_eq!(supervisor.stop(Duration::from_secs(1)), StopOutcome::Killed);
    }

    #[test]
    fn starting_records_the_role_and_arguments() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let host = FakeHost::new(Arc::clone(&writes), vec![], StopOutcome::NotRunning);
        let mut supervisor = Supervisor::new(Box::new(host));
        assert_eq!(supervisor.role(), None);
        assert!(!supervisor.running());

        supervisor
            .start(
                Role::Controller,
                &["--target".to_owned(), "482193776".to_owned()],
            )
            .expect("start");

        assert_eq!(supervisor.role(), Some(Role::Controller));
        assert!(supervisor.running());
        let recorded = writes
            .lock()
            .expect("writes")
            .first()
            .cloned()
            .expect("spawn record");
        assert!(recorded.contains("controller"), "{recorded}");
        assert!(recorded.contains("--target 482193776"), "{recorded}");
    }

    #[test]
    fn writing_goes_through_the_supervisor() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let host = FakeHost::new(Arc::clone(&writes), vec![], StopOutcome::NotRunning);
        let mut supervisor = Supervisor::new(Box::new(host));
        supervisor.start(Role::Controller, &[]).expect("start");
        supervisor
            .write("password 73912054\n")
            .expect("write reaches the host");
        assert!(
            writes
                .lock()
                .expect("writes")
                .iter()
                .any(|line| line == "password 73912054\n")
        );
    }

    #[test]
    fn a_spawn_failure_is_surfaced_and_the_role_is_not_recorded() {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let host = FakeHost::new(Arc::clone(&writes), vec![], StopOutcome::NotRunning)
            .failing("exe missing");
        let mut supervisor = Supervisor::new(Box::new(host));
        let error = supervisor
            .start(Role::Agent, &[])
            .expect_err("spawn must fail");
        assert!(error.contains("exe missing"), "{error}");
        assert_eq!(supervisor.role(), None);
        assert!(!supervisor.running());
    }

    #[test]
    fn a_missing_engine_exe_is_reported_by_the_real_host() {
        let dir = temp_log_dir("missing-exe");
        let mut host = RealHost::new(dir.join("does-not-exist.exe"), dir.join("logs"));
        let error = host.spawn(Role::Agent, &[]).expect_err("missing exe");
        assert!(error.contains("cannot start the agent engine"), "{error}");
        assert!(!host.running());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stopping_a_real_host_without_an_engine_is_not_running() {
        let dir = temp_log_dir("not-running");
        let mut host = RealHost::new(dir.join("does-not-exist.exe"), dir.join("logs"));
        assert_eq!(host.stop(Duration::from_secs(1)), StopOutcome::NotRunning);
        assert!(host.drain().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_small_log_is_appended_without_rotation() {
        let dir = temp_log_dir("append");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("controller.log");
        std::fs::write(&path, "first\n").expect("old log");

        let mut log = open_log(&dir, Role::Controller).expect("open log");
        writeln!(log, "second").expect("append");
        drop(log);

        assert_eq!(
            std::fs::read_to_string(&path).expect("log"),
            "first\nsecond\n"
        );
        assert!(!dir.join("controller.log.1").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_log_over_two_mebibytes_is_rotated_and_replaces_the_old_one() {
        let dir = temp_log_dir("rotate");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("agent.log");
        std::fs::write(&path, vec![b'x'; MAX_LOG_BYTES as usize + 1]).expect("big log");
        let rotated = dir.join("agent.log.1");
        std::fs::write(&rotated, "older").expect("old rotated log");

        let mut log = open_log(&dir, Role::Agent).expect("open log");
        writeln!(log, "new line").expect("append");
        drop(log);

        assert_eq!(
            std::fs::metadata(&rotated).expect("rotated").len(),
            MAX_LOG_BYTES + 1
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("fresh log"),
            "new line\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn opening_a_log_creates_the_missing_directory() {
        let dir = temp_log_dir("nested").join("logs");
        let log = open_log(&dir, Role::Agent);
        assert!(log.is_some(), "the log directory must be created");
        assert!(dir.join("agent.log").exists());
        drop(log);
        let _ = std::fs::remove_dir_all(dir.parent().expect("parent"));
    }

    fn temp_log_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("reachly-engine-{}-{tag}", std::process::id()))
    }
}
