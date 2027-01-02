//! The same as tests/hypervisor.test.mjs, and what only exists here.
//! Needs the wasm32 build and the image; WASMOS_WASM names another build.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::sleep;
use wasmos_hypervisor::{directory, Create, Error, Hypervisor, Limits, Options, Spawn, State, Stream, Vm};

const MB: usize = 1 << 20;
const SPIN: [&str; 3] = ["/bin/bash", "-c", "while :; do :; done"];

/// Tests that measure time cannot share the CPU.
async fn alone() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::const_new(());
    LOCK.lock().await
}

fn options(threads: usize, idle: u64) -> Options {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let wasm = std::env::var_os("WASMOS_WASM").map_or(root.join("target/wasm32-unknown-unknown/release/wasmos.wasm"), PathBuf::from);
    let wasm = std::fs::read(&wasm).unwrap_or_else(|e| panic!("{}: {e}", wasm.display()));
    let mut o = Options::new(wasm, directory(root.join("image")));
    o.threads = threads;
    o.idle = Duration::from_millis(idle);
    o.cache = Some(env!("CARGO_TARGET_TMPDIR").into());
    o
}
async fn start(threads: usize, idle: u64) -> Hypervisor {
    Hypervisor::new(options(threads, idle)).await.unwrap()
}
fn create(hv: &Hypervisor, name: &str, limits: Limits) -> Vm {
    hv.create(Create { name: (!name.is_empty()).then(|| name.into()), limits, ..Create::default() }).unwrap()
}
fn new(hv: &Hypervisor) -> Vm {
    create(hv, "", Limits::default())
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(15);
    while !f() {
        assert!(Instant::now() < end, "{what}");
        sleep(Duration::from_millis(10)).await;
    }
}
async fn all<T: Send + 'static>(f: impl IntoIterator<Item = impl Future<Output = T> + Send + 'static>) -> Vec<T> {
    let tasks: Vec<_> = f.into_iter().map(tokio::spawn).collect();
    let mut r = Vec::new();
    for t in tasks {
        r.push(t.await.unwrap());
    }
    r
}
/// Owns the VM so that it can run as a task.
async fn exec(vm: Vm, command: impl Into<String>) -> (i32, String) {
    let r = vm.exec(&command.into()).await.unwrap();
    (r.code, r.text())
}

#[tokio::test(flavor = "multi_thread")]
async fn vms_are_separate_and_share_nothing() {
    let _l = alone().await;
    let hv = start(2, 200).await;
    let (a, b) = (new(&hv), new(&hv));
    a.write_file("/root/f", "a", 0o644).await.unwrap();
    let r = all([exec(a.clone(), "cat f"), exec(b, "cat f")]).await;
    assert_eq!(r, [(0, "a".into()), (1, String::new())]);
    assert_eq!(a.read_file("/root/f").await.unwrap(), b"a");
    assert!(matches!(a.read_file("/root/g").await, Err(Error::Errno(_, 2))));
    assert!(matches!(a.spawn(["/bin/nothing"], Spawn::default()).await, Err(Error::Errno(_, 2))));
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_vm_sleeps_in_little_memory_and_wakes_up_with_its_programs() {
    let _l = alone().await;
    let hv = start(2, 200).await;
    let vm = create(&hv, "idle", Limits::default());
    let mut p = vm.spawn(["/bin/bash", "-c", "x=42; while read y; do echo $x$y; done"], Spawn::default()).await.unwrap();
    for word in ["a", "b"] {
        until("does not sleep", || vm.info().state == State::Asleep).await;
        assert!(vm.info().host_memory < MB, "{} bytes", vm.info().host_memory);
        p.write(format!("{word}\n")).await.unwrap();
        let (stream, d) = p.output().await.unwrap();
        assert_eq!((stream, d), (1, format!("42{word}\n").into_bytes()));
    }
    p.close_input().await.unwrap();
    assert_eq!(p.wait().await.unwrap(), 0);
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timer_wakes_a_sleeping_vm_on_time() {
    let _l = alone().await;
    let hv = start(2, 200).await;
    let vm = new(&hv);
    let began = Instant::now();
    let r = tokio::spawn(exec(vm.clone(), "a=$(date +%s%N); sleep 2; b=$(date +%s%N); echo $(((b - a) / 1000000))"));
    until("does not sleep", || vm.info().state == State::Asleep).await;
    let (_, inside) = r.await.unwrap();
    let ms = began.elapsed().as_millis();
    assert!((2000..3000).contains(&ms), "{ms} ms outside");
    let ms: u32 = inside.trim().parse().unwrap();
    assert!((2000..3000).contains(&ms), "{ms} ms inside");
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn clones_continue_independently() {
    let _l = alone().await;
    let hv = start(2, 200).await;
    let vm = create(&hv, "first", Limits::default());
    vm.exec("echo 1 > f").await.unwrap();
    let copy = vm.clone_as("second").await.unwrap();
    all([exec(vm.clone(), "echo 2 >> f"), exec(copy.clone(), "echo 3 >> f")]).await;
    assert_eq!(exec(vm.clone(), "cat f").await.1, "1\n2\n");
    assert_eq!(exec(copy.clone(), "cat f").await.1, "1\n3\n");
    assert!(vm.clone_as("second").await.is_err_and(|e| e.to_string().contains("there is a VM")));
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clone_has_the_running_programs() {
    let _l = alone().await;
    let hv = start(2, 60000).await;
    let vm = new(&hv);
    let mut p = vm.spawn(["/bin/bash", "-c", "x=1; while read y; do x=$x$y; echo $x; done"], Spawn::default()).await.unwrap();
    p.write("2\n").await.unwrap();
    assert_eq!(p.output().await.unwrap().1, b"12\n");
    let copy = vm.clone_as("copy").await.unwrap();
    assert_eq!(vm.info().state, State::Awake);
    let mut q = copy.attach(p.pid).await.unwrap();
    q.write("3\n").await.unwrap();
    p.write("4\n").await.unwrap();
    assert_eq!(q.output().await.unwrap().1, b"123\n");
    assert_eq!(p.output().await.unwrap().1, b"124\n");
    p.kill(9).await.unwrap();
    assert_eq!(p.wait().await.unwrap(), 137);
    copy.remove().await;
    assert!(matches!(q.wait().await, Err(Error::Gone)));
    assert!(copy.exec("true").await.is_err());
    // The name is free again.
    vm.clone_as("copy").await.unwrap();
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn files_survive_many_sleeps() {
    let _l = alone().await;
    let hv = start(2, 60000).await;
    let vm = new(&hv);
    let sum = exec(vm.clone(), "head -c 30M /dev/urandom > f; sha256sum f").await;
    for i in 0..5 {
        vm.sleep().await.unwrap();
        assert_eq!(vm.info().state, State::Asleep);
        // Some compiled code, and pages that become free
        assert_eq!(exec(vm.clone(), format!("seq 20000 > g{i}; rm g{i}; sha256sum f")).await, sum);
    }
    let copy = vm.clone_as("copy").await.unwrap();
    vm.remove().await;
    assert_eq!(exec(copy, "sha256sum f").await, sum);
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_limit() {
    let _l = alone().await;
    let hv = start(2, 200).await;
    let vm = create(&hv, "", Limits { memory: 64 * MB, ..Limits::default() });
    let r = exec(vm.clone(), r#"head -c 200M /dev/zero > f; echo $?; rm f; x=$(head -c 200M /dev/zero | tr "\0" a)"#).await;
    assert_eq!(r, (137, "1\n".into()));
    assert_eq!(exec(vm.clone(), "echo ok").await.1, "ok\n");
    vm.set_limits(Limits { memory: 128 * MB, ..Limits::default() }).await.unwrap();
    assert_eq!(exec(vm.clone(), "head -c 80M /dev/zero > f; echo $?").await.1, "0\n");
    assert!(vm.set_limits(Limits { cpus: 17.0, ..Limits::default() }).await.is_err());
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cpu_time_follows_weights_and_limits() {
    let _l = alone().await;
    let hv = start(1, 2000).await;
    let d = Limits::default();
    let vms = [Limits { weight: 1.0, ..d }, Limits { weight: 3.0, ..d }, Limits { cpus: 0.1, ..d }].map(|l| create(&hv, "", l));
    for v in &vms {
        v.spawn(SPIN, Spawn::default()).await.unwrap();
    }
    sleep(Duration::from_millis(1500)).await;
    let cpu = || vms.iter().map(|v| v.info().cpu.as_secs_f64() * 1e3).collect::<Vec<_>>();
    let before = cpu();
    sleep(Duration::from_millis(3000)).await;
    let used: Vec<f64> = cpu().iter().zip(before).map(|(a, b)| a - b).collect();
    let ratio = used[1] / used[0];
    assert!((2.3..3.9).contains(&ratio), "weights: {used:?}");
    assert!((150.0..450.0).contains(&used[2]), "limit: {used:?}");
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn busy_vms_spread_over_the_threads() {
    let _l = alone().await;
    let hv = start(2, 200).await;
    let vms = [new(&hv), new(&hv)];
    for v in &vms {
        v.spawn(SPIN, Spawn::default()).await.unwrap();
    }
    until("not spread", || vms.iter().all(|v| v.info().load > 0.7)).await;
    // Others still get their turn.
    let t = Instant::now();
    assert_eq!(exec(new(&hv), "echo ok").await.1, "ok\n");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn more_vms_than_memory() {
    let _l = alone().await;
    let mut o = options(2, 60000);
    o.memory = 8 * MB;
    let hv = Hypervisor::new(o).await.unwrap();
    let vms: Vec<_> = (0..20).map(|_| new(&hv)).collect();
    let numbers: Vec<_> = (0..20).map(|i| (0, format!("{i}\n"))).collect();
    let r = all(vms.iter().enumerate().map(|(i, v)| exec(v.clone(), format!("echo {i} > f; cat f")))).await;
    assert_eq!(r, numbers);
    assert!(hv.info().vms.iter().any(|v| v.state == State::Asleep));
    let r = all(vms.iter().map(|v| exec(v.clone(), "cat f"))).await;
    assert_eq!(r, numbers);
    assert!(hv.info().awake <= 12 * MB, "{}", hv.info().awake);
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn templates() {
    let _l = alone().await;
    let hv = start(2, 200).await;
    // Another text each time, so that it is not in the cache.
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    hv.template("mine", &format!("echo {stamp} > /root/f")).await.unwrap();
    assert!(hv.template("mine", "").await.is_err());
    assert!(hv.template("bad", "exit 3").await.is_err_and(|e| e.to_string().contains("ended with 3")));
    let create = || Create { template: Some("mine".into()), ..Create::default() };
    assert_eq!(exec(hv.create(create()).unwrap(), "cat f").await.1, format!("{stamp}\n"));
    assert_eq!(exec(new(&hv), "cat f").await.0, 1);
    hv.close().await;
    // This time it comes from a file.
    let hv = start(2, 200).await;
    hv.template("mine", &format!("echo {stamp} > /root/f")).await.unwrap();
    assert_eq!(exec(hv.create(create()).unwrap(), "cat f").await.1, format!("{stamp}\n"));
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn templates_learn() {
    let _l = alone().await;
    let count = "for ((i = 0, s = 0; i < 20000; i++)); do ((s += i * i % 7)); done; echo $s";
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let setup = format!("echo {stamp} > /root/f");
    let create = || Create { template: Some("mine".into()), ..Create::default() };
    let hv = start(2, 200).await;
    hv.template("mine", &setup).await.unwrap();
    let plain = hv.create(create()).unwrap();
    let want = exec(plain.clone(), count).await;
    let before = plain.info().stats.regions;
    assert!(hv.learn("mine", "false").await.is_err());
    hv.learn("mine", &format!("echo changed > f; {count}")).await.unwrap();
    assert!(hv.learn("mine", "true").await.is_err());
    let data = hv.export_template("mine").await.unwrap();
    hv.close().await;
    // From the cache, and from another machine
    for import in [false, true] {
        let hv = start(2, 200).await;
        if import {
            hv.import_template("mine", data.clone()).await.unwrap();
        } else {
            hv.template("mine", &setup).await.unwrap();
            hv.learn("mine", &format!("echo changed > f; {count}")).await.unwrap();
        }
        let vm = hv.create(create()).unwrap();
        for _ in 0..2 {
            assert_eq!(exec(vm.clone(), count).await, want);
            let n = vm.info().stats.regions;
            assert!(n * 3 < before, "{n} instead of {before} regions");
            until("does not sleep", || vm.info().state == State::Asleep).await;
        }
        assert_eq!(exec(vm, "cat f").await.1, format!("{stamp}\n"));
        hv.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn input_output_and_timeout() {
    let _l = alone().await;
    let hv = start(2, 200).await;
    let vm = new(&hv);
    let big: Vec<u8> = (0..20_000_000u32).map(|i| (i ^ i >> 9) as u8).collect();
    let r = vm.exec_with(["/bin/cat"], Spawn { stdin: Some(big.clone()), ..Spawn::default() }).await.unwrap();
    assert!(r.stdout == big);
    let env = vec![("A".into(), "b c".into())];
    let r = vm.exec_with(["/bin/bash", "-c", "echo $A; pwd; echo e >&2; exit 7"], Spawn { env, cwd: "/tmp".into(), ..Spawn::default() });
    let r = r.await.unwrap();
    assert_eq!((r.code, r.text().as_str(), &r.stderr[..]), (7, "b c\n/tmp\n", &b"e\n"[..]));
    let r = vm.exec_with(["/bin/sleep", "100"], Spawn { timeout: Some(Duration::from_millis(300)), ..Spawn::default() }).await.unwrap();
    assert!(r.timed_out && r.code == 137);
    let mut p = vm.spawn(["/bin/bash", "-c", "stty size; read; stty size"], Spawn { tty: Some((30, 100)), ..Spawn::default() }).await.unwrap();
    assert_eq!(p.output().await.unwrap().1, b"30 100\r\n");
    p.resize(40, 120).await.unwrap();
    p.write("\n").await.unwrap();
    let mut out = Vec::new();
    while let Some((_, d)) = p.output().await {
        out.extend(d);
    }
    assert!(String::from_utf8_lossy(&out).contains("40 120"), "{out:?}");
    hv.close().await;
}

/// Output that nobody takes stops the VM instead of filling memory.
#[tokio::test(flavor = "multi_thread")]
async fn output_waits_for_the_reader() {
    let _l = alone().await;
    let hv = start(2, 200).await;
    let vm = new(&hv);
    let mut p = vm.spawn(["/bin/bash", "-c", "head -c 100M /dev/zero"], Spawn::default()).await.unwrap();
    until("does not start", || vm.info().load > 0.0).await;
    until("does not stop", || vm.info().load == 0.0).await;
    let mut n = 0;
    while let Some((_, d)) = p.output().await {
        n += d.len();
    }
    assert_eq!(n, 100 * MB);
    assert_eq!(p.wait().await.unwrap(), 0);
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connections() {
    let _l = alone().await;
    let mut o = options(2, 100);
    // A server in this process: says who was asked for, then echoes.
    o.connect = Some(Arc::new(|host, port| {
        Box::pin(async move {
            if host != "10.0.0.1" {
                return Err(std::io::ErrorKind::ConnectionRefused.into());
            }
            let (guest, mut s) = tokio::io::duplex(1 << 16);
            tokio::spawn(async move {
                s.write_all(format!("{host} {port}\n").as_bytes()).await?;
                let mut buf = vec![0; 1 << 16];
                while let n @ 1.. = s.read(&mut buf).await? {
                    s.write_all(&buf[..n]).await?;
                }
                s.write_all(b"end\n").await?;
                s.shutdown().await
            });
            Ok(Box::new(guest) as Box<dyn Stream>)
        })
    }));
    let hv = Hypervisor::new(o).await.unwrap();
    let vm = new(&hv);
    let r = exec(vm.clone(), "exec 3<>/dev/tcp/10.0.0.1/81; read a <&3; echo hello >&3; read b <&3; echo $a $b").await;
    assert_eq!(r, (0, "10.0.0.1 81 hello\n".into()));
    assert_ne!(exec(vm.clone(), "exec 3<>/dev/tcp/10.0.0.2/81").await.0, 0);
    // More than the buffers on the way hold
    let open = "exec 3<>/dev/tcp/10.0.0.1/81; read a <&3; ";
    let r = exec(vm.clone(), format!("{open} head -c 30M /dev/zero >&3 & head -c 30M <&3 | wc -c")).await;
    assert_eq!(r, (0, format!("{}\n", 30 * MB)));
    // The guest never reads, so the server stops to read as well.
    let r = exec(vm.clone(), format!("{open} head -c 200M /dev/zero >&3; echo $a")).await;
    assert_eq!(r, (0, "10.0.0.1 81\n".into()));
    assert_eq!(exec(vm.clone(), "echo ok").await.1, "ok\n");
    // A VM with a connection stays awake; after `sleep` it looks closed.
    let mut p = vm.spawn(["/bin/bash", "-c", "exec 3<>/dev/tcp/10.0.0.1/81; read a <&3; echo $a; read b <&3; echo $?"], Spawn::default()).await.unwrap();
    assert_eq!(p.output().await.unwrap().1, b"10.0.0.1 81\n");
    sleep(Duration::from_millis(500)).await;
    assert_eq!(vm.info().state, State::Awake);
    vm.sleep().await.unwrap();
    assert_eq!(vm.info().state, State::Asleep);
    p.write("\n").await.unwrap();
    assert_eq!(p.output().await.unwrap().1, b"1\n");
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_image_ends_only_the_vm() {
    let _l = alone().await;
    let mut o = options(2, 200);
    let load = o.image.clone();
    // More than the template has loaded already
    o.cache = None;
    o.setup = String::new();
    let broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let b = broken.clone();
    o.image = Arc::new(move |name| match b.load(std::sync::atomic::Ordering::Relaxed) {
        true => Err(std::io::ErrorKind::NotFound.into()),
        false => load(name),
    });
    let hv = Hypervisor::new(o).await.unwrap();
    let (a, b) = (new(&hv), new(&hv));
    broken.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(matches!(a.exec("echo").await, Err(Error::Image(_))));
    assert_eq!(a.info().state, State::Failed);
    assert!(a.exec("echo").await.is_err());
    broken.store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(exec(b, "echo ok").await.1, "ok\n");
    hv.close().await;
}

/// Whatever is under way when a VM goes away gets an answer.
#[tokio::test(flavor = "multi_thread")]
async fn removal_ends_calls() {
    let _l = alone().await;
    let hv = start(2, 5).await;
    for i in 0..60 {
        let vm = new(&hv);
        let calls: Vec<_> = (0..4).map(|_| tokio::spawn({ let vm = vm.clone(); async move { vm.exec("echo; sleep 0.01; echo").await.is_ok() } })).collect();
        sleep(Duration::from_millis(i % 20)).await;
        vm.remove().await;
        for c in calls {
            tokio::time::timeout(Duration::from_secs(5), c).await.expect("no answer").unwrap();
        }
    }
    assert_eq!(hv.info().awake, 0);
    let vms: Vec<_> = (0..4).map(|_| new(&hv)).collect();
    let calls: Vec<_> = vms.iter().map(|v| tokio::spawn(exec_result(v.clone()))).collect();
    sleep(Duration::from_millis(5)).await;
    hv.close().await;
    for c in calls {
        let r = tokio::time::timeout(Duration::from_secs(5), c).await.expect("no answer").unwrap();
        assert!(matches!(r, Err(Error::Gone)), "{r:?}");
    }
}
async fn exec_result(vm: Vm) -> wasmos_hypervisor::Result<wasmos_hypervisor::Output> {
    vm.exec("sleep 100").await
}

#[tokio::test(flavor = "multi_thread")]
async fn code_compiled_in_advance_works_without_the_jit() {
    let _l = alone().await;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let file = root.join("target/wasm32-unknown-unknown/release/code.wasm");
    let code = std::fs::read(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    for _ in 0..2 {
        let mut o = options(2, 200);
        (o.code, o.jit) = (Some(code.clone()), 0);
        // The second time it comes from the cache.
        let hv = Hypervisor::new(o).await.unwrap();
        let vm = new(&hv);
        assert_eq!(exec(vm.clone(), "for i in {1..500}; do ((s += i)); done; echo $s").await, (0, "125250\n".into()));
        until("does not sleep", || vm.info().state == State::Asleep).await;
        assert_eq!(exec(vm, "seq 2000 | sort -rn | head -1").await, (0, "2000\n".into()));
        hv.close().await;
    }
    let mut o = options(1, 200);
    o.code = Some(b"\0asm\x01\0\0\0".to_vec());
    assert!(matches!(Hypervisor::new(o).await, Err(Error::Invalid(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_moves_to_another_hypervisor() {
    let _l = alone().await;
    let (a, b) = (start(1, 200).await, start(1, 200).await);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    a.template("mine", &format!("echo {stamp} > /root/f")).await.unwrap();
    let vm = a.create(Create { template: Some("mine".into()), ..Create::default() }).unwrap();
    let script = "x=1; while read y; do x=$x$y; echo $x; done";
    let p = vm.spawn(["/bin/bash", "-c", script], Spawn::default()).await.unwrap();
    vm.spawn(["/bin/bash", "-c", "sleep 1; echo late > late"], Spawn::default()).await.unwrap();
    p.write("2\n").await.unwrap();
    vm.exec("echo more >> f; sleep 0.1").await.unwrap();
    let data = vm.export().await.unwrap();
    assert!(data.len() < 4 * MB, "{} bytes", data.len());

    assert!(b.import("moved", data.clone()).await.is_err_and(|e| e.to_string().contains("template")));
    b.import_template("theirs", a.export_template("mine").await.unwrap()).await.unwrap();
    a.close().await;
    for n in [0, 7, 40, data.len() / 2, data.len() - 1] {
        assert!(b.import("moved", data[..n].to_vec()).await.is_err());
    }
    let vm = b.import("moved", data).await.unwrap();
    let mut p = vm.attach(p.pid).await.unwrap();
    p.write("3\n").await.unwrap();
    assert_eq!(p.output().await.unwrap(), (1, b"123\n".to_vec()));
    assert_eq!(exec(vm.clone(), "cat f").await.1, format!("{stamp}\nmore\n"));
    sleep(Duration::from_millis(1200)).await;
    assert_eq!(exec(vm, "cat late").await.1, "late\n");
    b.close().await;
}

/// Work of different kinds; each line of the output is the same every time.
const WORK: &str = r#"for k in $(seq 5); do (
    i=0; while ((i < 10000)); do ((i++)); done; echo $i
    seq 1 6000 | sort -rn | awk '{s += $1 % 977} END {print s}'
    for i in $(seq 8); do echo $i | tr 1 2 | head -1; done | md5sum
    head -c 500000 /usr/bin/bash | gzip -5 | gzip -dc | sha256sum
    perl -e 'my %h; $h{$_ % 1000} .= chr(65 + $_ % 26) for 1..15000; print length($h{7}), "\n"'
) > out$k & done; wait; cat out? | sort | uniq -c"#;

#[tokio::test(flavor = "multi_thread")]
async fn programs_run_on_several_cpus() {
    let _l = alone().await;
    let hv = start(4, 60000).await;
    let four = Limits { cpus: 4.0, ..Limits::default() };
    let (one, vm) = (new(&hv), create(&hv, "four", four));
    assert_eq!(exec(vm.clone(), "nproc; cat /sys/devices/system/cpu/online").await.1, "4\n0-3\n");
    let result = exec(one.clone(), WORK).await;
    assert_eq!(result.1.lines().count(), 5, "{}", result.1);
    for _ in 0..2 {
        assert_eq!(exec(vm.clone(), WORK).await, result);
    }
    // It goes on while the VM is copied, sleeps, and changes.
    let work = tokio::spawn(exec(vm.clone(), format!("rm out?; {WORK}; touch done")));
    let mut copies = Vec::new();
    for i in 0..4 {
        sleep(Duration::from_millis(40)).await;
        copies.push(vm.clone_as(&format!("copy{i}")).await.unwrap());
        vm.set_limits(Limits { cpus: [1.0, 3.0, 2.0][i % 3], ..four }).await.unwrap();
        vm.sleep().await.unwrap();
        // Any call wakes it up.
        assert_eq!(exec(vm.clone(), "echo $((6 * 7))").await.1, "42\n");
    }
    assert_eq!(work.await.unwrap(), result);
    for c in &copies {
        let read = "while [ ! -e done ]; do sleep 0.1; done; cat out? | sort | uniq -c";
        assert_eq!(exec(c.clone(), read).await, result);
        c.remove().await;
    }
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cpus_of_a_vm_share_its_limits() {
    let _l = alone().await;
    let hv = start(2, 60000).await;
    let d = Limits::default();
    let used = |vms: &[Vm]| vms.iter().map(|v| v.info().cpu.as_secs_f64()).collect::<Vec<_>>();
    // Two programs on two CPUs, then the same with a limit, and next to another VM.
    let vm = create(&hv, "", Limits { cpus: 2.0, ..d });
    for _ in 0..4 {
        vm.spawn(SPIN, Spawn::default()).await.unwrap();
    }
    let vms = [vm.clone(), new(&hv)];
    let during = async |ms| {
        sleep(Duration::from_millis(300)).await;
        let before = used(&vms);
        sleep(Duration::from_millis(ms)).await;
        used(&vms).iter().zip(before).map(|(a, b)| (a - b) * 1e3 / ms as f64).collect::<Vec<_>>()
    };
    let load = during(1000).await;
    assert!(load[0] > 1.6, "{load:?}");
    vm.set_limits(Limits { cpus: 1.5, ..d }).await.unwrap();
    let load = during(2000).await;
    assert!((1.2..1.7).contains(&load[0]), "{load:?}");
    vm.set_limits(Limits { cpus: 2.0, ..d }).await.unwrap();
    vms[1].spawn(SPIN, Spawn::default()).await.unwrap();
    let load = during(2000).await;
    assert!(load[1] > 0.75, "{load:?}");
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn several_cpus_run_out_of_memory() {
    let _l = alone().await;
    let hv = start(4, 60000).await;
    let vm = create(&hv, "", Limits { memory: 96 * MB, cpus: 4.0, ..Limits::default() });
    for _ in 0..3 {
        let r = vm.exec("for i in 1 2 3 4 5 6; do (x=$(head -c 60M /dev/zero | tr '\\0' a); echo ${#x}) & done; wait; echo end").await.unwrap();
        assert!(r.text().ends_with("end\n"), "{r:?}");
        assert_eq!(exec(vm.clone(), "seq 100 | sort -n | tail -1").await, (0, "100\n".into()));
    }
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_is_copied_while_its_memory_grows() {
    let _l = alone().await;
    let hv = start(4, 60000).await;
    let vm = create(&hv, "", Limits { cpus: 4.0, ..Limits::default() });
    let grow = "for k in 1 2 3 4; do perl -e 'my $s = 0; for my $n (1..12) { my @a = (1..$n * 9000); $s += $a[-1] } print \"$s\\n\"' & done; wait";
    for i in 0..3 {
        let work = tokio::spawn(exec(vm.clone(), grow));
        for k in 0..5 {
            sleep(Duration::from_millis(25)).await;
            let copy = vm.clone_as(&format!("copy{i}-{k}")).await.unwrap();
            assert_eq!(exec(copy.clone(), "echo ok").await.1, "ok\n");
            copy.remove().await;
        }
        assert_eq!(work.await.unwrap(), (0, "702000\n".repeat(4)));
        vm.sleep().await.unwrap();
    }
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn vms_share_the_image() {
    let _l = alone().await;
    let hv = start(2, 60000).await;
    let vm = new(&hv);
    // Reads much, and keeps a part of it mapped while the VM sleeps.
    let read = "find /usr/lib /usr/share -type f -links 1 -size +20k | sort | xargs cat | sha256sum";
    let sum = exec(vm.clone(), read).await;
    let held = "exec 3< <(perl -e '$| = 1; require POSIX; print 1; sleep 1000'); head -c1 <&3; sleep 1000";
    let p = vm.spawn(["/bin/bash", "-c", held], Spawn::default()).await.unwrap();
    let before = vm.info().host_memory;
    assert!(before < 12 * MB, "{before}");
    let mut vms = vec![vm.clone()];
    for i in 0..3 {
        vm.sleep().await.unwrap();
        // Its copies of perl are its own.
        assert!(vm.info().host_memory < (1 + 4 * i) * MB, "{}", vm.info().host_memory);
        assert_eq!(exec(vm.clone(), format!("cp /usr/bin/perl p{i}; echo x >> p{i}; cmp p{i} /usr/bin/perl; perl -e 'print {i}'")).await.1, format!("{i}"));
        vms.push(vm.clone_as(&format!("c{i}")).await.unwrap());
    }
    // Less memory than the files have, so pages come and go.
    vm.set_limits(Limits { memory: 40 * MB, ..Limits::default() }).await.unwrap();
    assert!(all(vms.iter().map(|v| exec(v.clone(), read))).await.iter().all(|r| *r == sum));
    let moved = vm.export().await.unwrap();
    let other = hv.import("moved", moved).await.unwrap();
    assert_eq!(exec(other.clone(), read).await, sum);
    assert!(other.attach(p.pid).await.is_ok());
    hv.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_starts_while_files_fill_the_memory() {
    let _l = alone().await;
    let hv = start(2, 60000).await;
    let vm = hv.create(Create { limits: Limits { memory: 32 * MB, ..Limits::default() }, ..Create::default() }).unwrap();
    let read = "while true; do find /usr/lib /usr/share -type f -links 1 -size +20k | xargs cat > /dev/null; done";
    vm.spawn(["/bin/bash", "-c", read], Spawn::default()).await.unwrap();
    for _ in 0..300 {
        assert_eq!(exec(vm.clone(), "echo ok").await, (0, "ok\n".into()));
    }
    hv.close().await;
}
