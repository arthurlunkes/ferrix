#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod cli;
#[cfg(unix)]
mod supervisor;

use cli::{Args, Command as Commands, DEFAULT_CONFIG};
#[cfg(feature = "admin")]
use ferrix::admin;
use ferrix::{config, health, http as proxy, metrics, tls as tls_plan};

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

#[cfg(feature = "admin")]
use admin::handlers::AdminState;
use config::store::ConfigStore;
use config::validate::validate;
use config::{ConfigLoad, FerrixConfig};
use health::HealthChecker;
use metrics::MetricsCollector;
use proxy::ProxyEngine;

fn resolve_config_path(args: &mut Args) {
    let legacy = args.config.with_extension("json");
    if args.config == Path::new(DEFAULT_CONFIG) && !args.config.exists() && legacy.exists() {
        eprintln!(
            "ferrix: using {} (JSON). YAML is now the config format; convert it with \
             `ferrix convert-config {} {}` and remove the old file.",
            legacy.display(),
            legacy.display(),
            DEFAULT_CONFIG
        );
        args.config = legacy;
    }
}

#[cfg(unix)]
fn spawn_workers(
    addr: SocketAddr,
    workers: usize,
    engine: Arc<ProxyEngine>,
    tls: Option<tokio_rustls::TlsAcceptor>,
) {
    let cores = ferrix::os::worker_cores(
        &engine.store.config().http.worker_cpu_affinity,
        workers.max(1),
    );
    for worker in 0..workers.max(1) {
        let core = cores.as_ref().map(|c| c[worker]);
        let engine = Arc::new((*engine).clone());
        let tls = tls.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("ferrix-worker-{}", worker))
            .spawn(move || {
                if let Some(core) = core {
                    if let Err(e) = ferrix::os::pin_current_thread(core) {
                        warn!(
                            "Worker {} could not be pinned to CPU {}: {}",
                            worker, core, e
                        );
                    }
                }
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .max_blocking_threads(2)
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        error!("Worker {} failed to create runtime: {}", worker, e);
                        return;
                    }
                };
                let listener = match bind_reuseport(addr) {
                    Ok(l) => l,
                    Err(e) => return error!("Failed to bind Proxy listener to {}: {}", addr, e),
                };
                runtime.block_on(async move {
                    ferrix::event::clock::enable_local_timers();
                    match tokio::net::TcpListener::from_std(listener) {
                        Ok(l) => ferrix::event::accept::serve(l, engine, addr.port(), tls).await,
                        Err(e) => error!("Proxy listener on {}: {}", addr, e),
                    }
                });
            });
        if let Err(e) = spawned {
            error!("Failed to start worker {} of {}: {}", worker, addr, e);
        }
    }
}

#[cfg(unix)]
fn bind_reuseport(addr: SocketAddr) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(4096)?;
    Ok(socket.into())
}

#[cfg(not(unix))]
fn spawn_workers(
    addr: SocketAddr,
    _workers: usize,
    engine: Arc<ProxyEngine>,
    tls: Option<tokio_rustls::TlsAcceptor>,
) {
    tokio::spawn(async move {
        match tokio::net::TcpListener::bind(&addr).await {
            Ok(l) => ferrix::event::accept::serve(l, engine, addr.port(), tls).await,
            Err(e) => error!("Failed to bind Proxy listener to {}: {}", addr, e),
        }
    });
}

/// The workers bind with SO_REUSEPORT, which would quietly share the port with another
/// Ferrix. This bind doesn't, so it fails when anything else is listening.
fn check_port_is_free(addr: SocketAddr) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use socket2::{Domain, Protocol, Socket, Type};
        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        socket.set_reuse_address(true)?;
        socket.bind(&addr.into())
    }
    #[cfg(not(unix))]
    std::net::TcpListener::bind(addr).map(drop)
}

fn port_hint(e: &std::io::Error, port: u16) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied if cfg!(windows) => "\n  Windows reserves this port \
             (`netsh interface ipv4 show excludedportrange protocol=tcp` lists the reserved \
             ranges) or another program holds it exclusively."
            .into(),
        std::io::ErrorKind::PermissionDenied => format!(
            "\n  Ports below 1024 need privileges. Either run as root, allow the \
             binary once with `sudo setcap cap_net_bind_service=+ep {}`, or use a \
             higher port (http.listen / listen_port, e.g. 8080).",
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "$(which ferrix)".into())
        ),
        std::io::ErrorKind::AddrInUse => {
            let command = if cfg!(windows) {
                format!("netstat -ano | findstr :{port}")
            } else if cfg!(target_os = "macos") {
                format!("sudo lsof -nP -iTCP:{port} -sTCP:LISTEN")
            } else {
                format!("sudo ss -ltnp 'sport = :{port}'")
            };
            format!(
                "\n  Another program (nginx, Apache, another Ferrix?) is using it: \
                 `{command}` shows which."
            )
        }
        _ => String::new(),
    }
}

/// What the running server is asked to do.
enum Request {
    Stop(&'static str),
    Reload,
}

#[cfg(unix)]
struct Control {
    hup: tokio::signal::unix::Signal,
    term: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Control {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            hup: signal(SignalKind::hangup())?,
            term: signal(SignalKind::terminate())?,
        })
    }

    async fn next(&mut self) -> Request {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => Request::Stop("Ctrl+C"),
            _ = self.term.recv() => Request::Stop("SIGTERM"),
            _ = self.hup.recv() => Request::Reload,
        }
    }
}

#[cfg(windows)]
struct Control {
    signals: Option<tokio::sync::mpsc::UnboundedReceiver<ferrix::os::windows::Signal>>,
    close: tokio::signal::windows::CtrlClose,
    shutdown: tokio::signal::windows::CtrlShutdown,
}

#[cfg(windows)]
impl Control {
    fn new() -> std::io::Result<Self> {
        let signals = ferrix::os::windows::listen()
            .map_err(|e| warn!("`ferrix stop` and `ferrix reload` won't reach this server: {e}"))
            .ok();
        Ok(Self {
            signals,
            close: tokio::signal::windows::ctrl_close()?,
            shutdown: tokio::signal::windows::ctrl_shutdown()?,
        })
    }

    async fn next(&mut self) -> Request {
        use ferrix::os::windows::Signal;
        let signals = &mut self.signals;
        let signal = async {
            match signals {
                Some(rx) => rx.recv().await,
                None => None,
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => Request::Stop("Ctrl+C"),
            _ = self.close.recv() => Request::Stop("console closed"),
            _ = self.shutdown.recv() => Request::Stop("system shutdown"),
            Some(s) = signal => match s {
                Signal::Stop => Request::Stop("ferrix stop"),
                Signal::Reload => Request::Reload,
            },
        }
    }
}

fn reload_config(store: &ConfigStore, path: &Path) {
    info!(
        "Reload requested: reading configuration from {}",
        path.display()
    );
    let new_cfg = match FerrixConfig::load_or_create(path) {
        Ok(ConfigLoad::Loaded(c)) | Ok(ConfigLoad::Created { config: c, .. }) => c,
        Err(e) => return warn!("Error reloading configuration: {}", e),
    };
    if !validate(&new_cfg).is_valid() {
        return warn!("New configuration has validation errors; keeping current config.");
    }
    let listeners = |c: &FerrixConfig| {
        let mut ports: Vec<u16> = c.vhosts.iter().map(|v| v.listen_port).collect();
        ports.sort_unstable();
        ports.dedup();
        (
            c.http.listen.clone(),
            c.http.protocols.clone(),
            ports,
            c.http.worker_threads,
            c.admin.listen.clone(),
            (
                c.http.http2.clone(),
                c.http.http3.clone(),
                c.http.proxy_protocol,
            ),
        )
    };
    let needs_restart = listeners(&store.config()) != listeners(&new_cfg);
    store.apply(new_cfg);
    info!("✔ Configuration reloaded successfully!");
    if needs_restart {
        warn!("Listen addresses, ports, protocols or worker threads changed: they only take effect after a restart (`systemctl restart ferrix` or `ferrix restart`).");
    }
}

fn spawn_plain_listener(addr: SocketAddr, engine: Arc<ProxyEngine>, workers: usize) {
    info!(
        "Reverse Proxy Traffic listening on http://{} ({} workers)",
        addr, workers
    );
    spawn_workers(addr, workers, engine, None);
}

fn spawn_tls_listener(
    addr: SocketAddr,
    engine: Arc<ProxyEngine>,
    source: tls_plan::TlsSource,
    workers: usize,
) -> Result<(), String> {
    let sni = ferrix::tls::sni::SniResolver::new(engine.store.clone(), addr.port());
    let resolver = sni
        .clone()
        .and_then(ferrix::tls::sni::tls_acceptor)
        .map_err(|e| {
            format!(
                "Failed to load TLS certificates for port {} (first: '{}', cert: {}): {}. \
                 This port will not start; other ports continue normally.",
                addr.port(),
                source.vhost_name,
                source.cert_path,
                e
            )
        })?;
    info!(
        "Reverse Proxy Traffic listening on https://{} (SNI certificates, {} workers)",
        addr, workers
    );
    #[cfg(feature = "http3")]
    if engine
        .store
        .config()
        .http
        .serves(config::HttpProtocol::Http3)
    {
        if let Ok(sni) = sni {
            if let Err(e) = ferrix::http::h3::spawn(addr, engine.clone(), sni) {
                error!("{}", e);
            }
        }
    }
    spawn_workers(addr, workers, engine, Some(resolver));
    Ok(())
}

const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;

fn trim_heap() {
    unsafe { libmimalloc_sys::mi_collect(true) };
}

fn main() -> ExitCode {
    ferrix::os::set_trim_hook(trim_heap);
    if std::env::var_os("MIMALLOC_PURGE_DELAY").is_none() {
        unsafe { libmimalloc_sys::mi_option_set(MI_OPTION_PURGE_DELAY, 10) };
    }

    #[cfg(unix)]
    if let Ok(Ok(mut args)) = Args::from_env() {
        let serves = matches!(args.command, Some(Commands::Run) | None)
            && !args.test
            && args.signal.is_none();
        if !serves {
            unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
        }
        let runs_server = serves && !args.worker_process;
        if runs_server && supervisor::enabled() {
            resolve_config_path(&mut args);
            ferrix::log::init("ferrix=info");
            return supervisor::run(&pid_file_path(&args.config));
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(configured_worker_threads())
        .enable_all()
        .build()
        .expect("failed to create Tokio runtime");
    runtime.block_on(async_main())
}

#[cfg(unix)]
fn configured_worker_threads() -> usize {
    2
}

#[cfg(not(unix))]
fn configured_worker_threads() -> usize {
    let default = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let Ok(Ok(args)) = Args::from_env() else {
        return default;
    };
    FerrixConfig::load(&args.config)
        .ok()
        .map(|c| c.http.worker_threads)
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

async fn async_main() -> ExitCode {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let mut args = match Args::from_env() {
        Ok(Ok(args)) => args,
        Ok(Err(cli::Early::Help)) => {
            print!("{}", cli::HELP);
            return ExitCode::SUCCESS;
        }
        Ok(Err(cli::Early::Version)) => {
            println!("ferrix {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("ferrix: {}", e);
            return ExitCode::FAILURE;
        }
    };
    resolve_config_path(&mut args);

    if args.test {
        return match run_test(&args.config) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::FAILURE
            }
        };
    }

    if let Some(ref sig) = args.signal {
        return match handle_signal(sig, &args).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::FAILURE
            }
        };
    }

    match args.command {
        Some(Commands::Test) => match run_test(&args.config) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::FAILURE
            }
        },
        Some(Commands::SplitConfig) => {
            let path = args.config.clone();
            let done = FerrixConfig::load(&path).and_then(|c| {
                let mut backup = path.as_os_str().to_owned();
                backup.push(".bak");
                std::fs::copy(&path, &backup).map_err(|e| e.to_string())?;
                ferrix::config::layout::save(&c, &path)
            });
            match done {
                Ok(()) => {
                    println!(
                        "✔ {} now holds the core settings; sites/, upstreams/ and streams/ \
                         were written next to it (previous file kept as .bak)",
                        path.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("ferrix: {}", e);
                    ExitCode::FAILURE
                }
            }
        }
        Some(Commands::ConvertConfig { ref from, ref to }) => {
            match FerrixConfig::load(from).and_then(|c| c.save_to_file(to)) {
                Ok(()) => {
                    println!("✔ {} written from {}", to.display(), from.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("ferrix: {}", e);
                    ExitCode::FAILURE
                }
            }
        }
        Some(Commands::Import {
            ref from,
            ref out,
            ref report,
        }) => match run_import(from, out.as_deref(), report.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::FAILURE
            }
        },
        Some(Commands::Start) => match handle_start(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error starting Ferrix: {}", e);
                ExitCode::FAILURE
            }
        },
        Some(Commands::Stop) => match handle_stop(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::FAILURE
            }
        },
        Some(Commands::Restart) => match handle_restart(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error restarting Ferrix: {}", e);
                ExitCode::FAILURE
            }
        },
        Some(Commands::Reload) => match handle_reload(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::FAILURE
            }
        },
        Some(Commands::Status) => match handle_status(&args).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{}", e);
                ExitCode::FAILURE
            }
        },
        Some(Commands::Run) | None => {
            ferrix::log::init("ferrix=info");

            let worker_process = args.worker_process;
            match run_server(args).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(message) => {
                    error!("{}", message);
                    #[cfg(unix)]
                    if worker_process {
                        return ExitCode::from(supervisor::EXIT_FATAL);
                    }
                    let _ = worker_process;
                    ExitCode::FAILURE
                }
            }
        }
    }
}

fn pid_file_path(config: &Path) -> PathBuf {
    if let Some(parent) = config.parent() {
        if parent == Path::new("") {
            PathBuf::from(".ferrix.pid")
        } else {
            parent.join(".ferrix.pid")
        }
    } else {
        PathBuf::from(".ferrix.pid")
    }
}

fn read_pid(pid_file: &Path) -> Option<u32> {
    if let Ok(content) = std::fs::read_to_string(pid_file) {
        content.trim().parse::<u32>().ok()
    } else {
        None
    }
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let found = unsafe { libc::kill(pid as i32, 0) } == 0;
        found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        ferrix::os::windows::is_running(pid)
    }
}

/// How long `ferrix stop` waits: the server's own `shutdown_timeout_ms` for requests in
/// flight, plus a margin for the process to exit.
fn stop_timeout(config: &Path) -> Duration {
    let drain = FerrixConfig::load(config)
        .unwrap_or_default()
        .http
        .shutdown_timeout_ms;
    Duration::from_millis(drain) + Duration::from_secs(3)
}

fn run_test(config_path: &Path) -> Result<(), String> {
    let config_path_str = config_path.to_string_lossy().to_string();
    let config = FerrixConfig::load(config_path)
        .map_err(|e| format!("ferrix: failed to load {}:\n  {}", config_path_str, e))?;

    let report = validate(&config);
    for issue in report.warnings() {
        eprintln!("ferrix: [warn] {}: {}", issue.path, issue.message);
    }

    if report.is_valid() {
        println!(
            "ferrix: the configuration file {} syntax is ok",
            config_path_str
        );
        println!(
            "ferrix: configuration file {} test is successful",
            config_path_str
        );
        Ok(())
    } else {
        let details = report
            .errors()
            .map(|i| format!("  - {}: {}", i.path, i.message))
            .collect::<Vec<_>>()
            .join("\n");
        Err(format!(
            "ferrix: the configuration file {} test failed:\n{}",
            config_path_str, details
        ))
    }
}

#[cfg(not(feature = "nginx-import"))]
fn run_import(
    _from: &Path,
    _out: Option<&Path>,
    _report_path: Option<&Path>,
) -> Result<(), String> {
    Err("ferrix: this build doesn't include the nginx importer (feature `nginx-import`)".into())
}

#[cfg(feature = "nginx-import")]
fn run_import(from: &Path, out: Option<&Path>, report_path: Option<&Path>) -> Result<(), String> {
    let result = ferrix::nginx::convert::import_file(from)
        .map_err(|e| format!("ferrix: failed to import {}:\n  {}", from.display(), e))?;

    match out {
        Some(path) => {
            result
                .config
                .save_to_file(path)
                .map_err(|e| format!("ferrix: {}", e))?;
            println!("✔ Converted configuration written to {}", path.display());
        }
        None => {
            let yaml = result
                .config
                .render(config::ConfigFormat::Yaml)
                .map_err(|e| {
                    format!("ferrix: failed to serialize converted configuration: {}", e)
                })?;
            println!("{}", yaml);
        }
    }

    if let Some(path) = report_path {
        std::fs::write(path, result.report.to_markdown())
            .map_err(|e| format!("ferrix: failed to write {}: {}", path.display(), e))?;
        println!("✔ Migration report written to {}", path.display());
    }

    println!("\n{}", result.report.to_text_summary());

    let validation = validate(&result.config);
    if !validation.is_valid() {
        println!(
            "\n⚠️  The converted configuration would not yet pass 'ferrix -t':\n{}",
            validation.summary()
        );
    }

    Ok(())
}

fn handle_start(args: &Args) -> Result<(), String> {
    let pid_file = pid_file_path(&args.config);
    if let Some(pid) = read_pid(&pid_file) {
        if is_pid_alive(pid) {
            println!("⚠️  Ferrix is already running (PID: {}).", pid);
            println!("💡 Use 'ferrix status' to check or 'ferrix stop' to stop.");
            return Ok(());
        } else {
            let _ = std::fs::remove_file(&pid_file);
        }
    }

    let (config, _) = match FerrixConfig::load_or_create(&args.config) {
        Ok(c) => match c {
            ConfigLoad::Loaded(cfg) => (cfg, None),
            ConfigLoad::Created {
                config,
                admin_token,
            } => (config, Some(admin_token)),
        },
        Err(e) => return Err(format!("Configuration error: {}", e)),
    };
    let report = validate(&config);
    if !report.is_valid() {
        return Err("Configuration has errors. Run 'ferrix -t' to see details.".into());
    }

    let exe = std::env::current_exe().map_err(|e| format!("Failed to get executable: {}", e))?;
    let log_path = "ferrix.log";
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|e| format!("Failed to open {}: {}", log_path, e))?;
    let err_file = log_file.try_clone().map_err(|e| e.to_string())?;

    let mut cmd = std::process::Command::new(exe);
    cmd.arg("run");
    cmd.arg("--config").arg(&args.config);
    if let Some(ref l) = args.admin_listen {
        cmd.arg("--admin-listen").arg(l);
    }
    if let Some(ref l) = args.http_listen {
        cmd.arg("--http-listen").arg(l);
    }
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(log_file);
    cmd.stderr(err_file);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x8;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        ferrix::os::windows::keep_stdio_private();
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn background process: {}", e))?;
    let pid = child.id();
    std::fs::write(&pid_file, pid.to_string())
        .map_err(|e| format!("Failed to write PID file: {}", e))?;

    // On Windows the server answers `is_pid_alive` once it's listening; elsewhere there is
    // no such signal, so give it a moment to fail.
    let started = Instant::now();
    let settle = Duration::from_millis(if cfg!(windows) { 10_000 } else { 500 });
    while started.elapsed() < settle {
        if !matches!(child.try_wait(), Ok(None)) {
            let _ = std::fs::remove_file(&pid_file);
            return Err(format!(
                "Process exited immediately after starting. Check {}",
                log_path
            ));
        }
        if cfg!(windows) && is_pid_alive(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    println!("✔ Ferrix successfully started in background (PID: {})", pid);
    println!("  🌐 HTTP Proxy:        http://{}", config.http.listen);
    println!("  ⚙️  Control Plane API: http://{}", config.admin.listen);
    println!("  📄 Configuration:     {}", args.config.display());
    println!("  📝 Logs written to:   {}", log_path);
    println!("\n💡 Use 'ferrix status' to check service or 'ferrix stop' to stop.");

    Ok(())
}

fn handle_stop(args: &Args) -> Result<(), String> {
    let pid_file = pid_file_path(&args.config);
    let pid = match read_pid(&pid_file) {
        Some(p) => p,
        None => return Err("No running Ferrix process found (.ferrix.pid is missing).".into()),
    };

    if !is_pid_alive(pid) {
        let _ = std::fs::remove_file(&pid_file);
        return Err(format!(
            "Process with PID {} is not running. PID file removed.",
            pid
        ));
    }

    let timeout = stop_timeout(&args.config);
    #[cfg(unix)]
    {
        if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
            return Err(format!(
                "Cannot stop Ferrix (PID: {}): {}",
                pid,
                std::io::Error::last_os_error()
            ));
        }
        let deadline = Instant::now() + timeout;
        while is_pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if is_pid_alive(pid) {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        use ferrix::os::windows::{signal, Process, Signal};
        let denied = |e: std::io::Error| {
            format!(
                "Cannot stop Ferrix (PID: {}): {} Use a terminal running as administrator, \
                 or as the account that started it.",
                pid, e
            )
        };
        let process = Process::open(pid).map_err(denied)?;
        signal(pid, Signal::Stop).map_err(denied)?;
        if !process.wait(timeout) {
            process.terminate().map_err(denied)?;
            process.wait(Duration::from_secs(5));
        }
    }

    let _ = std::fs::remove_file(&pid_file);
    println!("✔ Ferrix (PID: {}) stopped successfully.", pid);
    Ok(())
}

fn handle_reload(args: &Args) -> Result<(), String> {
    let pid_file = pid_file_path(&args.config);
    let pid = match read_pid(&pid_file) {
        Some(p) => p,
        None => return Err("No running Ferrix process found (.ferrix.pid is missing).".into()),
    };

    if !is_pid_alive(pid) {
        let _ = std::fs::remove_file(&pid_file);
        return Err(format!("Process with PID {} is not running.", pid));
    }

    run_test(&args.config)?;

    #[cfg(unix)]
    {
        let res = unsafe { libc::kill(pid as i32, libc::SIGHUP) };

        if res == 0 {
            println!("✔ Reload signal sent to Ferrix (PID: {}).", pid);
            println!("  Configuration reloaded without dropping active connections.");
            Ok(())
        } else {
            Err("Failed to send signal to process.".into())
        }
    }
    #[cfg(windows)]
    {
        ferrix::os::windows::signal(pid, ferrix::os::windows::Signal::Reload)
            .map_err(|e| format!("Cannot reload Ferrix (PID: {}): {}", pid, e))?;
        println!("✔ Reload signal sent to Ferrix (PID: {}).", pid);
        println!("  Configuration reloaded without dropping active connections.");
        Ok(())
    }
}

fn handle_restart(args: &Args) -> Result<(), String> {
    println!("Restarting Ferrix...");
    let _ = handle_stop(args);
    std::thread::sleep(Duration::from_millis(300));
    handle_start(args)
}

async fn handle_status(args: &Args) -> Result<(), String> {
    let pid_file = pid_file_path(&args.config);
    let pid = read_pid(&pid_file);

    match pid {
        Some(p) if is_pid_alive(p) => {
            println!("● Ferrix is running (PID: {})", p);
            println!("  📄 Configuration:   {}", args.config.display());
            println!("  📝 PID file:        {}", pid_file.display());
            if Path::new("ferrix.log").exists() {
                println!("  📋 Log file:        ferrix.log");
            }

            let admin_url = if let Some(ref listen) = args.admin_listen {
                format!("http://{}", listen)
            } else if let Ok(c) = FerrixConfig::load(&args.config) {
                format!("http://{}", c.admin.listen)
            } else {
                "http://127.0.0.1:8081".to_string()
            };

            let client = ferrix::http::upstream::UpstreamClient::new(
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(1),
                false,
            );
            let probe = client
                .send(
                    &axum::http::Method::GET,
                    &admin_url,
                    "/",
                    &axum::http::HeaderMap::new(),
                    ferrix::http::upstream::OutgoingBody::Empty,
                )
                .await;
            if probe.is_ok_and(|r| r.status().is_success()) {
                println!("  ⚙️  Control Plane API: {} (Online)", admin_url);
            }
            println!("\n💡 To stop the server: ferrix stop");
            println!("💡 To reload config:   ferrix reload");
            Ok(())
        }
        _ => {
            if pid.is_some() {
                let _ = std::fs::remove_file(&pid_file);
            }
            println!("○ Ferrix is stopped.");
            println!("\n💡 To start:");
            println!("   ferrix run      (run in foreground)");
            println!("   ferrix start    (run in background)");
            Ok(())
        }
    }
}

async fn handle_signal(signal: &str, args: &Args) -> Result<(), String> {
    match signal.to_lowercase().as_str() {
        "stop" | "quit" => handle_stop(args),
        "reload" | "hup" => handle_reload(args),
        "restart" => handle_restart(args),
        "status" => handle_status(args).await,
        other => Err(format!(
            "Unknown signal '{}'. Valid signals: stop, reload, restart, status",
            other
        )),
    }
}

async fn run_server(args: Args) -> Result<(), String> {
    let config_path = args.config.to_string_lossy().to_string();

    info!("Starting Ferrix v{}", env!("CARGO_PKG_VERSION"));
    info!("Loading configuration from: {}", config_path);

    let (mut config, generated_token) = match FerrixConfig::load_or_create(&args.config)? {
        ConfigLoad::Loaded(c) => (c, None),
        ConfigLoad::Created {
            config,
            admin_token,
        } => (config, Some(admin_token)),
    };

    if let Some(addr) = args.admin_listen {
        config.admin.listen = addr;
    }
    if let Some(addr) = args.http_listen {
        config.http.listen = addr;
    }

    let report = validate(&config);
    for issue in report.warnings() {
        warn!(path = %issue.path, "{}", issue.message);
    }

    if !report.is_valid() {
        let details = report
            .errors()
            .map(|i| format!("  - {}: {}", i.path, i.message))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!(
            "Configuration in {} has errors and Ferrix will not start:\n{}",
            config_path, details
        ));
    }

    if let Some(token) = &generated_token {
        info!("──────────────────────────────────────────────────────────────");
        info!(" Initial configuration created at {}", config_path);
        info!(" Generated admin token: {}", token);
        info!(
            " Use it in dashboard or as: Authorization: Bearer {}",
            token
        );
        info!("──────────────────────────────────────────────────────────────");
    }

    let admin_listen = config.admin.listen.clone();
    let proxy_listen = config.http.listen.clone();

    let proxy_host = proxy_listen
        .rsplit_once(':')
        .map(|(host, _)| host.to_string())
        .unwrap_or_else(|| "0.0.0.0".to_string());
    let port_plan = tls_plan::plan_ports(&config);

    if let Some(n) = config.http.worker_rlimit_nofile {
        match ferrix::os::set_nofile_limit(n) {
            Ok(got) if got < n => warn!(
                "worker_rlimit_nofile: wanted {}, the hard limit allows {} (raise it as root or with ulimit)",
                n, got
            ),
            Ok(got) => info!("Open-file limit set to {}", got),
            Err(e) => warn!("worker_rlimit_nofile: {}", e),
        }
    }

    let store = Arc::new(ConfigStore::new(config, config_path.clone()));
    let metrics = MetricsCollector::new(1000);
    metrics.start_rps_ticker();
    let health_checker = Arc::new(HealthChecker::new());

    health_checker
        .clone()
        .start_background_checker(store.clone());

    let proxy_engine = Arc::new(ProxyEngine::new(
        store.clone(),
        metrics.clone(),
        health_checker.clone(),
    ));
    proxy_engine.start_background_sweeper();
    ferrix::tls::acme::AcmeManager::new(store.clone(), proxy_engine.acme_challenges.clone())
        .start();

    let admin_enabled = store.config().admin.enabled;
    #[cfg(feature = "admin")]
    let admin_handle = {
        let admin_state = AdminState {
            store: store.clone(),
            metrics: metrics.clone(),
            health_checker: health_checker.clone(),
        };
        let admin_listen_clone = admin_listen.clone();
        tokio::spawn(async move {
            if !admin_enabled {
                info!("Control Plane API disabled (admin.enabled = false)");
                return;
            }
            admin::serve(admin_listen_clone, admin_state).await;
        })
    };
    #[cfg(not(feature = "admin"))]
    let admin_handle = {
        if admin_enabled {
            warn!("admin.enabled is set, but this build has no admin API (feature `admin`)");
        }
        tokio::spawn(async {})
    };

    for plan in &port_plan {
        let addr: SocketAddr = format!("{}:{}", proxy_host, plan.port)
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], plan.port)));
        if let Err(e) = check_port_is_free(addr) {
            return Err(format!(
                "cannot listen on {}: {}{}",
                addr,
                e,
                port_hint(&e, plan.port)
            ));
        }
    }

    let proxy_workers = store.config().http.worker_threads;
    let mut proxy_ports_summary = Vec::with_capacity(port_plan.len());
    for plan in &port_plan {
        let addr: SocketAddr = format!("{}:{}", proxy_host, plan.port)
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], plan.port)));

        match &plan.tls {
            Some(source) => {
                proxy_ports_summary.push(format!("https://{}", addr));
                if let Err(e) =
                    spawn_tls_listener(addr, proxy_engine.clone(), source.clone(), proxy_workers)
                {
                    error!("{}", e);
                }
            }
            None => {
                proxy_ports_summary.push(format!("http://{}", addr));

                spawn_plain_listener(addr, proxy_engine.clone(), proxy_workers);
            }
        }
    }

    for stream in store.config().streams.clone() {
        proxy_ports_summary.push(format!(
            "{}://{} -> {}",
            match stream.protocol {
                config::StreamProtocol::Tcp => "tcp",
                config::StreamProtocol::Udp => "udp",
            },
            stream.listen,
            stream.upstream
        ));
        ferrix::stream::spawn(proxy_engine.clone(), stream);
    }

    let pid_file = pid_file_path(&args.config);
    if !args.worker_process {
        let _ = std::fs::write(&pid_file, std::process::id().to_string());
    }

    println!("\n┌──────────────────────────────────────────────────────────────────┐");
    println!("│  ⚡ Ferrix v{:<52}│", env!("CARGO_PKG_VERSION"));
    println!("│     Reverse Proxy & Control Plane running                        │");
    println!("├──────────────────────────────────────────────────────────────────┤");
    for port_url in &proxy_ports_summary {
        println!("│  🌐 Proxy:             {:<42}│", port_url);
    }
    if admin_enabled {
        println!("│  ⚙️  Control Plane API: http://{:<42}│", admin_listen);
    }
    println!("│  📄 Configuration:     {:<42}│", config_path);
    println!("│                                                                  │");
    println!("│  💡 Tip: Run 'ferrix --help' to see all commands.                │");
    println!("│  🛑 Press Ctrl+C to shut down the server.                        │");
    println!("└──────────────────────────────────────────────────────────────────┘\n");

    ferrix::os::trim_allocator();
    ferrix::os::release_startup_pages();

    let mut control =
        Control::new().map_err(|e| format!("Failed to listen for shutdown signals: {}", e))?;
    let reason = loop {
        match control.next().await {
            Request::Stop(reason) => break reason,
            Request::Reload => reload_config(&store, &args.config),
        }
    };
    println!("\n🛑 Gracefully shutting down Ferrix... Goodbye!");
    info!(
        "Shutdown requested ({}), gracefully exiting Ferrix...",
        reason
    );

    let wait = store.config().http.shutdown_timeout_ms;
    if wait > 0 {
        let left = ferrix::event::drain::drain(std::time::Duration::from_millis(wait)).await;
        if left > 0 {
            warn!(
                "Shutdown timeout reached with {} request(s) still running",
                left
            );
        }
    }
    if !args.worker_process {
        let _ = std::fs::remove_file(&pid_file);
    }
    admin_handle.abort();

    Ok(())
}
