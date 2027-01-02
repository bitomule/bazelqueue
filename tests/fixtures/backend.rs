use std::{
    env, fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::{ffi::OsStrExt, net::UnixStream, process::CommandExt},
    path::Path,
    process, thread,
    time::Duration,
};

/// Stands in for Bazel: `info` names a server, an up-to-date check exits with the
/// code in `check`, and every check or run is appended to `log`.
fn bazel(state: &Path, arguments: &[String]) {
    let record = |line: &str| {
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(state.join("log"))
            .unwrap();
        writeln!(log, "{line}").unwrap();
    };
    if arguments.iter().any(|arg| arg == "info") {
        if let Ok(delay) = fs::read_to_string(state.join("info_delay_ms")) {
            thread::sleep(Duration::from_millis(delay.trim().parse().unwrap()));
        }
        println!("output_base: {}", state.join("output_base").display());
        println!(
            "server_pid: {}",
            fs::read_to_string(state.join("server_pid")).unwrap().trim()
        );
        println!("release: release 8.4.2");
        return;
    }
    if arguments
        .iter()
        .any(|arg| arg == "--check_up_to_date" || arg == "--check_tests_up_to_date")
    {
        record("check");
        if let Ok(socket) = fs::read_to_string(state.join("check_hold")) {
            let mut connection = UnixStream::connect(socket.trim()).unwrap();
            connection.write_all(b"R").unwrap();
            let mut release = [0; 1];
            connection.read_exact(&mut release).unwrap();
        }
        process::exit(
            fs::read_to_string(state.join("check")).map_or(1, |code| code.trim().parse().unwrap()),
        );
    }
    record("run");
    if let Some(events) = arguments
        .iter()
        .find_map(|arg| arg.strip_prefix("--build_event_json_file="))
    {
        fs::write(events, "{\"id\":{\"buildFinished\":{}}}\n").unwrap();
    }
    if state.join("ignore_interrupt").exists() {
        // SAFETY: ignoring a signal installs no handler.
        unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    }
    if arguments.iter().any(|arg| arg == "run") {
        let hold = fs::read_to_string(state.join("hold")).ok();
        match arguments
            .iter()
            .find_map(|arg| arg.strip_prefix("--script_path="))
        {
            Some(script) => write_program_script(script, hold.as_deref()),
            None => program(hold.as_deref()),
        }
        return;
    }
    if let Ok(socket) = fs::read_to_string(state.join("hold")) {
        let mut connection = UnixStream::connect(socket.trim()).unwrap();
        connection.write_all(b"R").unwrap();
        let mut release = [0; 1];
        connection.read_exact(&mut release).unwrap();
        if release == *b"I" {
            process::exit(8);
        }
    }
}

/// What `bazel run` leaves behind with `--script_path`: a script for the program,
/// which must not see the fixture's own Bazel switch.
fn write_program_script(script: &str, hold: Option<&str>) {
    let executable = env::current_exe().unwrap();
    fs::write(
        script,
        format!(
            "#!/bin/sh\nexec env -u BAZELQUEUE_FIXTURE_BAZEL '{}' program '{}'\n",
            executable.display(),
            hold.unwrap_or("").trim()
        ),
    )
    .unwrap();
    fs::set_permissions(script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// The program of a `bazel run`: waits to be released, refuses a queue reservation
/// inherited from the build, echoes stdin and exits with 3.
fn program(hold: Option<&str>) {
    if let Some(socket) = hold.filter(|socket| !socket.trim().is_empty()) {
        let mut connection = UnixStream::connect(socket.trim()).unwrap();
        connection.write_all(b"R").unwrap();
        let mut release = [0; 1];
        connection.read_exact(&mut release).unwrap();
    }
    if env::var_os("BAZELQUEUE_ACTIVE").is_some() {
        process::exit(97);
    }
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap();
    std::io::stdout().write_all(&input).unwrap();
    process::exit(3);
}

fn main() {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    if let Some(state) = env::var_os("BAZELQUEUE_FIXTURE_BAZEL") {
        let arguments: Vec<_> = arguments
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        return bazel(Path::new(&state), &arguments);
    }
    match arguments.first().and_then(|arg| arg.to_str()) {
        Some("tree-hold") => {
            let status = process::Command::new(env::current_exe().unwrap())
                .arg("memory-hold")
                .arg(&arguments[1])
                .status()
                .unwrap();
            process::exit(status.code().unwrap_or(1));
        }
        Some("mapped-tree-hold") => {
            let file = fs::File::open(&arguments[2]).unwrap();
            let length = file.metadata().unwrap().len() as usize;
            // SAFETY: a private read-only mapping of a file this process keeps open.
            let mapping = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    length,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE,
                    std::os::fd::AsRawFd::as_raw_fd(&file),
                    0,
                )
            };
            assert_ne!(mapping, libc::MAP_FAILED);
            // SAFETY: the mapping above is `length` readable bytes.
            let pages = unsafe { std::slice::from_raw_parts(mapping.cast::<u8>(), length) };
            let touched: u64 = pages
                .iter()
                .step_by(4096)
                .map(|byte| u64::from(*byte))
                .sum();
            std::hint::black_box(touched);
            let status = process::Command::new(env::current_exe().unwrap())
                .arg("tree-hold")
                .arg(&arguments[1])
                .status()
                .unwrap();
            process::exit(status.code().unwrap_or(1));
        }
        Some("memory-hold") => {
            let allocation = vec![1_u8; 128 * 1024 * 1024];
            let mut connection = UnixStream::connect(&arguments[1]).unwrap();
            connection.write_all(b"R").unwrap();
            let mut release = [0; 1];
            connection.read_exact(&mut release).unwrap();
            std::hint::black_box(allocation);
        }
        Some("hold") => {
            let mut connection = UnixStream::connect(&arguments[1]).unwrap();
            connection.write_all(b"R").unwrap();
            let mut release = [0; 1];
            connection.read_exact(&mut release).unwrap();
            process::exit(
                arguments
                    .get(2)
                    .and_then(|arg| arg.to_str())
                    .unwrap_or("0")
                    .parse()
                    .unwrap(),
            );
        }
        // One level of a build action: in its own process group, waiting on the next.
        Some("wrap") => {
            let mut connection = UnixStream::connect(&arguments[1]).unwrap();
            connection.write_all(b"R").unwrap();
            let status = process::Command::new(&arguments[2])
                .args(&arguments[3..])
                .process_group(0)
                .status()
                .unwrap();
            process::exit(status.code().unwrap_or(1));
        }
        Some("orphan") => {
            #[allow(clippy::zombie_processes)]
            process::Command::new(&arguments[1])
                .args(&arguments[2..])
                .spawn()
                .unwrap();
        }
        Some("server") => {
            let _worker = (!arguments[1].is_empty()).then(|| {
                process::Command::new(env::current_exe().unwrap())
                    .arg("hold")
                    .arg(&arguments[1])
                    .spawn()
                    .unwrap()
            });
            loop {
                thread::park();
            }
        }
        Some("tcp") => {
            let mut control = UnixStream::connect(&arguments[1]).unwrap();
            let port: u16 = arguments[2].to_str().unwrap().parse().unwrap();
            let remote = TcpStream::connect(("::1", port)).unwrap();
            let listener = TcpListener::bind("[::1]:0").unwrap();
            control.write_all(b"R").unwrap();
            control
                .write_all(&listener.local_addr().unwrap().port().to_be_bytes())
                .unwrap();
            let client = listener.accept().unwrap();
            let mut release = [0; 1];
            control.read_exact(&mut release).unwrap();
            drop((remote, client));
        }
        Some("echo") => {
            let mut input = Vec::new();
            std::io::stdin().read_to_end(&mut input).unwrap();
            std::io::stdout().write_all(&input).unwrap();
        }
        Some("argv") => println!(
            "{}",
            serde_json::to_string(
                &arguments[1..]
                    .iter()
                    .map(|arg| arg.as_bytes())
                    .collect::<Vec<_>>()
            )
            .unwrap()
        ),
        Some("program") => program(arguments.get(1).and_then(|arg| arg.to_str())),
        Some("exit") => process::exit(arguments[1].to_str().unwrap().parse().unwrap()),
        Some("identity") => println!("{}", process::id()),
        Some("tty") => {
            use std::io::{BufRead, IsTerminal};
            println!("tty:{}", std::io::stdin().is_terminal());
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line).unwrap();
            println!("echo:{}", line.trim());
            process::exit(0);
        }
        _ => process::exit(2),
    }
}
