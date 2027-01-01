// Compile what common programs run, so that VMs start with fast code.
// Usage: node scripts/precompile.mjs IMAGE OUTPUT [COMMANDS]
// COMMANDS is a shell script to run instead of the one below.
import { readFileSync, writeFileSync } from 'node:fs';
import { createVM } from '../host/node.mjs';

const [image, output, commands] = process.argv.slice(2);
if (!output) throw new Error('usage: precompile.mjs IMAGE OUTPUT [COMMANDS]');
const script = commands
  ? readFileSync(commands, 'utf8')
  : `cd /tmp; rm -rf t; mkdir t; cd t
ls; ls -la --color /etc /usr/bin; cat /etc/passwd; pwd; id; date; uname -a; env; df -h; free -m; ps aux; stat /; top -bn1
seq 3000 > n; sort -R n | sort -n | uniq -c | tail -1; sort -k1 -r /etc/passwd; cut -d: -f1 /etc/passwd; tr a-z A-Z < /etc/passwd; wc n; head -2 n; tail -2 n; paste n n | tail -1
grep -rn root /etc; grep -E '^[a-f]+:x' /etc/passwd; sed -E 's/([a-z]+):x/\\1=y/g' /etc/passwd; awk -F: '{s+=$3; n[$7]++} END {for (k in n) print k, n[k]; print s}' /etc/passwd; find / -xdev -name '*.conf' -size -10k; find . -type f | xargs ls -l
for i in {1..300}; do x=$((i * i)); [[ $x == *5 ]] && y+=($x); done; echo "\${y[@]: -3}"; f() { local a=$1; echo "\${a%.*}"; }; f a.b; case abc in a*) echo a;; esac; printf '%05d\\n' 42
perl -e 'my %h; for (1..20000) { $h{$_ % 100} .= chr(65 + $_ % 26) } print join(",", map { length } sort values %h), "\\n"; my $s = join "", 1..2000; my $n = () = $s =~ /1[0-9]2/g; print "$n\\n"; printf "%.3f\\n", sqrt 2'
cp -r /etc e; tar -czf e.tgz e; rm -r e; tar -xzf e.tgz; diff -r e /etc; gzip -k n; gunzip -c n.gz | cmp - n; xz -k n; xz -dc n.xz | tail -1; zstd -q n; zstd -dc n.zst | tail -1
sha256sum n; md5sum n; sha1sum n; base64 n | tail -1; od -c n | tail -1; dd if=/dev/zero of=z bs=64k count=20; cat z z > z2; cmp z z2; mv z z3; ln -s z3 l; readlink -f l; chmod 600 z3; touch q; rm -f q
dpkg -l; dpkg -L bash; dpkg-query -W; apt-cache policy bash; apt-get --version; apt-get -s install bash; apt-config dump
bash -c 'echo \$(echo a | cat)'; (sleep 0.01 & wait); sh -c 'i=0; while [ $i -lt 200 ]; do i=$((i + 1)); done; echo $i'; cat <<X | tee o
text
X
cd /; rm -rf /tmp/t`;

const vm = await createVM({ image, code: null, jit: 0, memoryLimit: 2 ** 31 });
const run = async () => {
  const r = await vm.exec(script, { timeout: 300_000 });
  if (r.timedOut) throw new Error('the commands take too long');
  return r;
};
// The first time shows which code there is; then regions are complete at once.
const { stderr } = await run();
vm.recordCode(1000);
await run();
await run();
const code = vm.exportCode();
writeFileSync(output, code);
console.log(`${vm.stats().regions} regions, ${(code.length / 1e6).toFixed(1)} MB`);
if (process.env.VERBOSE) console.log(stderr);
process.exit();
