//! External bounded supervisor for the S06 Windows test; build with rustc.
use std::{
    env,
    ffi::c_void,
    fs,
    io::{self, Write},
    os::windows::io::AsRawHandle,
    path::Path,
    process::{Child, Command, Stdio},
    ptr, thread,
    time::{Duration, Instant},
};
type H = *mut c_void;
#[repr(C)]
#[derive(Default)]
struct Basic {
    pt: i64,
    jt: i64,
    flags: u32,
    min: usize,
    max: usize,
    active: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}
#[repr(C)]
#[derive(Default)]
struct Io {
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: u64,
}
#[repr(C)]
#[derive(Default)]
struct Extended {
    basic: Basic,
    io: Io,
    pm: usize,
    jm: usize,
    ppm: usize,
    pjm: usize,
}
#[repr(C)]
#[derive(Default)]
struct Ft {
    lo: u32,
    hi: u32,
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(a: H, n: *const u16) -> H;
    fn SetInformationJobObject(j: H, c: i32, i: H, n: u32) -> i32;
    fn AssignProcessToJobObject(j: H, p: H) -> i32;
    fn CloseHandle(h: H) -> i32;
    fn GetProcessTimes(p: H, c: *mut Ft, e: *mut Ft, k: *mut Ft, u: *mut Ft) -> i32;
    fn OpenProcess(a: u32, i: i32, p: u32) -> H;
    fn WaitForSingleObject(h: H, m: u32) -> u32;
}
struct Job(H);
impl Job {
    fn new() -> Self {
        unsafe {
            let h = CreateJobObjectW(ptr::null_mut(), ptr::null());
            assert!(!h.is_null());
            let mut x = Extended::default();
            x.basic.flags = 0x2000;
            assert_ne!(
                SetInformationJobObject(
                    h,
                    9,
                    (&mut x as *mut Extended).cast(),
                    std::mem::size_of::<Extended>() as u32
                ),
                0
            );
            Self(h)
        }
    }
    fn add(&self, p: &Child) {
        unsafe {
            assert_ne!(
                AssignProcessToJobObject(self.0, p.as_raw_handle().cast()),
                0,
                "assign: {}",
                io::Error::last_os_error()
            )
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        unsafe { assert_ne!(CloseHandle(self.0), 0) }
    }
}
fn creation(h: H) -> u64 {
    let (mut c, mut e, mut k, mut u) = (Ft::default(), Ft::default(), Ft::default(), Ft::default());
    unsafe { assert_ne!(GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u), 0) };
    (u64::from(c.hi) << 32) | u64::from(c.lo)
}
fn wait_gate(p: &Path) {
    let start = Instant::now();
    while !p.is_file() {
        assert!(
            start.elapsed() < Duration::from_secs(25),
            "supervisor gate timed out"
        );
        thread::sleep(Duration::from_millis(10))
    }
}
fn main() {
    let args: Vec<_> = env::args_os().collect();
    let mode = args[1].to_str().unwrap();
    if mode == "sleep" {
        thread::sleep(Duration::from_secs(60));
        return;
    }
    if mode == "driver" {
        let dir = Path::new(&args[2]);
        wait_gate(&dir.join("go"));
        let c = Command::new(env::current_exe().unwrap())
            .arg("sleep")
            .spawn()
            .unwrap();
        fs::write(
            dir.join("descendant"),
            format!("{} {}", c.id(), creation(c.as_raw_handle().cast())),
        )
        .unwrap();
        thread::sleep(Duration::from_secs(60));
        return;
    }
    let dir = Path::new(&args[2]);
    fs::create_dir(dir).expect("fresh supervisor directory");
    let gate = dir.join("go");
    let control = mode == "control";
    let mut sentinel = if control {
        Some(
            Command::new(env::current_exe().unwrap())
                .arg("sleep")
                .spawn()
                .unwrap(),
        )
    } else {
        None
    };
    let mut command = if control {
        let mut c = Command::new(env::current_exe().unwrap());
        c.arg("driver").arg(dir);
        c
    } else {
        let mut c = Command::new(&args[3]);
        c.args(["--exact","s06_windows_cross_process_wait::real_sdk_governance_waits_on_work_initialization_guard","--ignored","--nocapture"]);
        c.env("HANDBOOK_D16_SUPERVISOR_GATE", &gate);
        c.env("HANDBOOK_D16_PARENT", &args[4]);
        c
    };
    command
        .stdout(Stdio::from(
            fs::File::create(dir.join("driver.stdout")).unwrap(),
        ))
        .stderr(Stdio::from(
            fs::File::create(dir.join("driver.stderr")).unwrap(),
        ));
    let job = Job::new();
    let mut driver = command.spawn().unwrap();
    job.add(&driver);
    println!(
        "assigned driver_pid={} creation={}",
        driver.id(),
        creation(driver.as_raw_handle().cast())
    );
    fs::write(&gate, b"go").unwrap();
    let mut descendant = ptr::null_mut();
    if control {
        let start = Instant::now();
        while !dir.join("descendant").is_file() {
            assert!(start.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(10))
        }
        let data = fs::read_to_string(dir.join("descendant")).unwrap();
        let mut it = data.split_whitespace();
        let pid: u32 = it.next().unwrap().parse().unwrap();
        let expected: u64 = it.next().unwrap().parse().unwrap();
        descendant = unsafe { OpenProcess(0x101000, 0, pid) };
        assert!(!descendant.is_null());
        assert_eq!(creation(descendant), expected);
        println!("bound descendant_pid={pid} creation={expected}")
    }
    let start = Instant::now();
    let timeout = if control {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(300)
    };
    let status = loop {
        if let Some(s) = driver.try_wait().unwrap() {
            break Some(s);
        }
        if start.elapsed() >= timeout {
            break None;
        }
        thread::sleep(Duration::from_millis(20))
    };
    drop(job);
    if status.is_none() {
        driver.wait().unwrap();
        println!("TIMEOUT job closed; driver reaped");
        if control {
            assert_eq!(unsafe { WaitForSingleObject(descendant, 5000) }, 0);
            assert!(sentinel.as_mut().unwrap().try_wait().unwrap().is_none());
            unsafe { CloseHandle(descendant) };
            let s = sentinel.as_mut().unwrap();
            s.kill().unwrap();
            s.wait().unwrap();
            println!("CONTROL PASS descendant terminated, sentinel survived");
            return;
        }
        std::process::exit(1)
    }
    let status = status.unwrap();
    println!("driver_exit={status}");
    io::stdout().flush().unwrap();
    if !status.success() {
        std::process::exit(1)
    }
}
