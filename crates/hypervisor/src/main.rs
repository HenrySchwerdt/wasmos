//! Command line: run a command in a fresh VM, or measure.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use wasmos_hypervisor::{directory, Create, Hypervisor, Options, Spawn};

const USAGE: &str = "usage: wasmos-hypervisor [--wasm FILE] [--image DIR] [--threads N] [--jit N] [--code FILE] [--learn FILE] [--cache DIR] COMMAND
  run [--put GUEST=HOST]... [PROGRAM [ARG...]]   run a program in a fresh VM; a shell if none is given
  bench [VMS]                                    measure start, clone, sleep and speed";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[tokio::main]
async fn main() {
    match start().await {
        // Does not wait for a read from the terminal.
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

async fn start() -> Result<i32> {
    let mut args = std::env::args().skip(1).peekable();
    let mut wasm = PathBuf::from("target/wasm32-unknown-unknown/release/wasmos.wasm");
    let mut image = PathBuf::from("image");
    let (mut threads, mut jit, mut ready, mut learn, mut cache) = (None, None, None, String::new(), None);
    let command = loop {
        let Some(a) = args.next() else { return Err(USAGE.into()) };
        let mut value = || args.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--wasm" => wasm = value()?.into(),
            "--image" => image = value()?.into(),
            "--threads" => threads = Some(value()?.parse()?),
            "--jit" => jit = Some(value()?.parse()?),
            "--code" => ready = Some(std::fs::read(value()?)?),
            "--learn" => learn = std::fs::read_to_string(value()?)?,
            "--cache" => cache = Some(PathBuf::from(value()?)),
            _ => break a,
        }
    };
    let code = std::fs::read(&wasm).map_err(|e| format!("{}: {e}", wasm.display()))?;
    let mut options = Options::new(code, directory(image));
    options.threads = threads.unwrap_or(options.threads);
    options.cache = cache;
    options.code = ready;
    options.learn = learn;
    options.jit = jit.unwrap_or(options.jit);
    match command.as_str() {
        "run" => {
            let mut files = Vec::new();
            while args.next_if_eq("--put").is_some() {
                let pair = args.next().unwrap_or_default();
                let (guest, host) = pair.split_once('=').ok_or("--put GUEST=HOST")?;
                files.push((guest.to_string(), std::fs::read(host)?));
            }
            let mut argv: Vec<String> = args.collect();
            if argv.is_empty() {
                argv.push("/bin/bash".into());
            }
            run(options, files, argv).await
        }
        "bench" => bench(options, args.next().map_or(Ok(20), |n| n.parse())?).await.map(|()| 0),
        _ => Err(USAGE.into()),
    }
}

async fn run(mut options: Options, files: Vec<(String, Vec<u8>)>, argv: Vec<String>) -> Result<i32> {
    if options.cache.is_none() {
        // Not worth it for one VM
        options.setup.clear();
        options.learn.clear();
    }
    let hv = Hypervisor::new(options).await?;
    let vm = hv.create(Create::default())?;
    for (path, d) in files {
        vm.write_file(&path, d, 0o755).await?;
    }
    let mut p = vm.spawn(argv, Spawn::default()).await?;
    let mut stdin = tokio::io::stdin();
    let (mut buf, mut open) = (vec![0; 1 << 16], true);
    loop {
        tokio::select! {
            o = p.output() => match o {
                Some((2, d)) => std::io::stderr().write_all(&d)?,
                Some((_, d)) => {
                    std::io::stdout().write_all(&d)?;
                    std::io::stdout().flush()?;
                }
                None => break,
            },
            n = stdin.read(&mut buf), if open => match n {
                // The program may have ended in the meantime.
                Ok(n @ 1..) => drop(p.write(&buf[..n]).await),
                _ => {
                    open = false;
                    let _ = p.close_input().await;
                }
            },
        }
    }
    let code = p.wait().await?;
    hv.close().await;
    Ok(code)
}

fn show(what: &str, mut d: Vec<Duration>) {
    d.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    println!("{what:<34}{:9.2} ms   ({:.2} to {:.2})", ms(d[d.len() / 2]), ms(d[0]), ms(d[d.len() - 1]));
}

async fn bench(mut options: Options, n: usize) -> Result<()> {
    options.idle = Duration::from_secs(3600);
    let t = Instant::now();
    let hv = Hypervisor::new(options).await?;
    show("hypervisor with template", vec![t.elapsed()]);
    let mut times: [Vec<Duration>; 6] = Default::default();
    let (mut asleep, mut awake) = (Vec::new(), Vec::new());
    let hi = "echo hi";
    for i in 0..n.max(1) {
        let mut at = Instant::now();
        let mut lap = |k: usize| {
            times[k].push(at.elapsed());
            at = Instant::now();
        };
        let vm = hv.create(Create::default())?;
        vm.exec(hi).await?;
        lap(0);
        let copy = vm.clone_as(&format!("a{i}")).await?;
        lap(1);
        copy.exec(hi).await?;
        lap(2);
        awake.push(vm.info().host_memory);
        vm.sleep().await?;
        lap(3);
        asleep.push(vm.info().host_memory);
        let copy2 = vm.clone_as(&format!("b{i}")).await?;
        lap(4);
        vm.exec(hi).await?;
        lap(5);
        for v in [vm, copy, copy2] {
            v.remove().await;
        }
    }
    let names = ["new VM and echo", "clone of an awake VM", "echo in that clone", "sleep", "clone of a sleeping VM", "wake up and echo"];
    for (name, d) in names.iter().zip(times) {
        show(name, d);
    }
    let vms: Vec<_> = (0..n * 10).map(|_| hv.create(Create::default())).collect::<std::result::Result<_, _>>()?;
    let t = Instant::now();
    let tasks: Vec<_> = vms.iter().map(|v| tokio::spawn({ let v = v.clone(); async move { v.exec(hi).await } })).collect();
    for t in tasks {
        t.await??;
    }
    show(&format!("{} new VMs and echo at once", vms.len()), vec![t.elapsed()]);
    println!("{:<34}{:9} bytes", "host memory of all of them", hv.info().awake);
    for v in vms {
        v.remove().await;
    }
    asleep.sort();
    awake.sort();
    println!("{:<34}{:9} bytes", "host memory of an awake VM", awake[awake.len() / 2]);
    println!("{:<34}{:9} bytes", "host memory of a sleeping VM", asleep[asleep.len() / 2]);

    let vm = hv.create(Create::default())?;
    vm.exec("head -c 50000000 /dev/zero > f").await?;
    for (what, command) in [("bash loop, 100000 times", "i=0; while ((i<100000)); do ((i++)); done"), ("sha256sum of 50 MB", "sha256sum f")] {
        for run in ["", " again"] {
            let t = Instant::now();
            let r = vm.exec(command).await?;
            if r.code != 0 {
                return Err(format!("{command}: {}", String::from_utf8_lossy(&r.stderr)).into());
            }
            show(&format!("{what}{run}"), vec![t.elapsed()]);
        }
    }
    println!("{:?}", vm.info().stats);
    hv.close().await;
    Ok(())
}
