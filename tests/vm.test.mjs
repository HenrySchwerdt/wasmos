import assert from 'node:assert/strict';
import { test } from 'node:test';
import { createVM, nodeOptions } from '../host/node.mjs';
import { VM } from '../host/vm.mjs';

const run = async (cmd, options) => (await createVM()).exec(cmd, options);

test('shell, pipes and Ubuntu tools', async () => {
  const r = await run('. /etc/os-release; echo $VERSION_ID; seq 5 | sort -r | tr "\\n" " "; dpkg --print-architecture');
  assert.deepEqual([r.code, r.stdout, r.stderr], [0, '26.04\n5 4 3 2 1 riscv64\n', '']);
});
test('exit code, stderr, stdin and environment', async () => {
  const r = await run('cat; echo $X >&2; exit 7', { stdin: 'hi', env: { X: 'err' } });
  assert.deepEqual([r.code, r.stdout, r.stderr], [7, 'hi', 'err\n']);
});
test('files in and out', async () => {
  const vm = await createVM();
  vm.writeFile('/tmp/in', 'abc');
  const r = await vm.exec('sha256sum < /tmp/in > /tmp/out');
  assert.equal(r.code, 0);
  const out = new TextDecoder().decode(await vm.readFile('/tmp/out'));
  assert.equal(out, 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  -\n');
});
test('timeout kills the command', async () => {
  const r = await run('sleep 60', { timeout: 300 });
  assert.equal(r.timedOut, true);
});
test('terminal and job control', async () => {
  const vm = await createVM();
  const p = vm.spawn(['/bin/bash', '--norc'], { tty: { rows: 24, cols: 80 } });
  let out = '';
  p.onoutput = (d) => (out += new TextDecoder().decode(d));
  const until = async (s) => {
    const end = Date.now() + 10000;
    while (!out.includes(s)) {
      if (Date.now() > end) assert.fail(`no ${JSON.stringify(s)} in ${JSON.stringify(out)}`);
      await new Promise((r) => setTimeout(r, 5));
    }
  };
  p.write('stty size; sleep 100\n');
  await until('24 80');
  await new Promise((r) => setTimeout(r, 200));
  p.write('\x03');
  p.write('echo code=$?\n');
  await until('code=130');
  p.write('exit 3\n');
  assert.equal(await p.exit, 3);
});
test('a snapshot carries running programs', async () => {
  const vm = await createVM();
  const p = vm.spawn(['/bin/bash', '-c', 'x=42; read y; echo $x$y']);
  await new Promise((r) => setTimeout(r, 500));
  const snapshot = await vm.snapshot();
  const answers = await Promise.all(
    ['a', 'b'].map(async (word) => {
      const copy = await VM.restore(nodeOptions(), snapshot);
      const q = copy.processes.get(p.pid);
      let out = '';
      q.onoutput = (d) => (out += new TextDecoder().decode(d));
      q.write(`${word}\n`);
      assert.equal(await q.exit, 0);
      return out;
    }),
  );
  assert.deepEqual(answers, ['42a\n', '42b\n']);
});
test('programs with adjusted data behave the same', async () => {
  const vm = await createVM();
  const all = 'for p in cat perl sed; do $p --version | head -2; done; perl -MPOSIX -MSocket -e "print POSIX::floor(2.5), inet_ntoa(INADDR_LOOPBACK)"; ldd /usr/bin/ls | wc -l';
  const first = await vm.exec(all);
  assert.match(first.stdout, /2127\.0\.0\.1/);
  for (let i = 0; i < 3; i++) assert.deepEqual(await vm.exec(all), first);
  // The file changes in place, and keeps its size.
  const other = `cd /tmp; cp /usr/bin/sed a; ./a --version >/dev/null; ./a --version >/dev/null; ./a --version | head -1
    cmp a /usr/bin/sed; perl -e 'open F, "+<", "a"; local $/; $_ = <F>; s/GNU sed/gnu SED/g; seek F, 0, 0; print F $_; close F'; ./a --version | head -1
    cp /usr/bin/grep a; echo abc | ./a -o b; echo abc | ./a -o b; echo abc | ./a -o b`;
  const r = await vm.exec(other);
  assert.match(r.stdout, /GNU sed.*\n.*gnu SED.*\nb\nb\nb\n$/, r.stdout + r.stderr);
});
test('file locks', async () => {
  const count = 'for i in 1 2 3; do (for j in $(seq 15); do (flock 9; n=$(cat c); echo $((n + 1)) > c) 9> l; done) & done; wait; cat c';
  assert.equal((await run(`cd /tmp; echo 0 > c; ${count}`)).stdout, '45\n');
  const taken = 'exec 9> l; flock 9; (flock -n 9 && echo same); flock -n l true || echo taken; exec 9>&-; flock -n l echo free';
  assert.equal((await run(`cd /tmp; ${taken}`)).stdout, 'same\ntaken\nfree\n');
  // Those of fcntl, for ranges and processes
  const perl = `use Fcntl; open F, '+>', 'f'; sub l { fcntl F, $_[0], pack('s s x4 q q i x4', $_[1], 0, $_[2], $_[3], 0) or return 'no'; 'yes' }
    print l(F_SETLK, F_WRLCK, 0, 10); if (!fork) { print l(F_SETLK, F_WRLCK, 5, 1), l(F_SETLK, F_WRLCK, 10, 5); exit } wait;
    print l(F_SETLK, F_WRLCK, 10, 5); l(F_SETLK, F_UNLCK, 0, 6); if (!fork) { print l(F_SETLK, F_WRLCK, 5, 1), l(F_SETLK, F_RDLCK, 6, 1); exit } wait`;
  assert.equal((await run(`cd /tmp; perl -e '$|=1;' -e "$P"`, { env: { P: perl } })).stdout, 'yesnoyesyesyesno');
});
test('find ends in /proc and stays on one file system', async () => {
  const vm = await createVM();
  const r = await vm.exec('find /proc/self/task | grep -c /task; find / -xdev | grep -c ^/proc/; find / >/dev/null 2>&1; echo end', { timeout: 20000 });
  const [all, below, end] = r.stdout.split('\n');
  assert.ok(all > 10 && all < 100, all);
  assert.deepEqual([below, end], ['0', 'end']);
});
test('pseudo terminals', async () => {
  const vm = await createVM();
  const r = await vm.exec(
    `script -qec 'tty; echo; stty size; test -t 0 && echo yes; ps -o tty= -p $$' /dev/null </dev/null
     script -qec 'exit 3' /dev/null </dev/null; echo "code $?"
     ls /dev/pts`,
    { timeout: 15000 },
  );
  assert.equal(r.stdout, '/dev/pts/0\r\n0 0\r\nyes\r\npts/0\r\ncode 3\n');
});
test('tar unpacks, and openat2 keeps to its limits', async () => {
  const vm = await createVM();
  const r = await vm.exec(
    `cd /tmp; mkdir a; echo in > a/f; ln -s /etc/hostname a/abs; ln -s ../out a/up; ln -s f a/ok; echo o > out
     tar -czf t.tgz -C / etc && mkdir x && tar -xzf t.tgz -C x && diff -r --no-dereference /etc x/etc && echo same
     perl -e '
       opendir(my $d, "a"); my $fd = fileno($d);
       for (["f", 8], ["ok", 8], ["abs", 8], ["up", 8], ["../out", 8], ["/f", 8], ["/f", 16], ["../f", 16], ["abs", 16], ["ok", 4], ["f", 4]) {
         my ($p, $l) = @$_; my $how = pack("QQQ", 0, 0, $l);
         my $r = syscall(437, $fd, $p, $how, 24); print $r >= 0 ? "ok" : $! + 0, " ";
       }'`,
    { timeout: 20000 },
  );
  assert.equal(r.stdout, 'same\nok ok 18 18 18 18 ok ok 2 40 ok ', r.stderr);
});
test('a program sees who is at the other end of a socket', async () => {
  const r = await (await createVM()).exec(
    String.raw`perl -MSocket -e '
      socket my $l, AF_UNIX, SOCK_STREAM, 0; bind $l, sockaddr_un("/tmp/s"); chmod 0777, "/tmp/s"; listen $l, 5;
      my $child = fork;
      if (!$child) { $) = 7; $> = 9; socket my $c, AF_UNIX, SOCK_STREAM, 0; connect $c, sockaddr_un("/tmp/s") or die $!; sysread $c, my $b, 1; exit }
      accept my $a, $l; my ($pid, $uid, $gid) = unpack "L3", getsockopt $a, 1, 17;
      print $pid == $child, " $uid $gid ", readlink "/proc/self/fd/" . unpack "L", getsockopt $a, 1, 77;'`,
    { timeout: 20000 },
  );
  assert.equal(r.stdout, '1 9 7 anon_inode:[pidfd]', r.stderr);
});
test('code compiled in advance works in another VM, also without a compiler', async () => {
  const cmd = `perl -e 'my %h; $h{$_ % 7} += $_ for 1..30000; print join ",", map { $h{$_} } 0..6'; for i in {1..200}; do ((s += i * i)); done; echo " $s"`;
  const first = await createVM({ code: null, jit: 0 });
  const { stdout } = await first.exec(cmd);
  first.recordCode(50);
  assert.equal((await first.exec(cmd)).stdout, stdout);
  const code = new WebAssembly.Module(first.exportCode());
  const options = { ...nodeOptions(), code, strict: true };
  for (const jit of [0, 50]) {
    const vm = await VM.create({ ...options, jit });
    assert.equal((await vm.exec(cmd)).stdout, stdout);
    // It survives a snapshot, where table indices are given out again.
    const again = await VM.restore({ ...options, jit }, await vm.snapshot());
    assert.equal((await again.exec(cmd)).stdout, stdout);
    if (!jit) assert.equal(again.stats().regions, 0);
  }
});
