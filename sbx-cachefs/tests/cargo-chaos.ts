const [S, bin, seedArg, countArg, id, idle, limit] = Deno.args;
const plain = bin === 'plain';
let stale = 0, group = 0;
const sh = async (script: string, ...args: string[]) => {
  const r = await new Deno.Command('sh', { args: ['-ec', script, 'sh', ...args] }).output();
  if (!r.success) throw new Error(script + ': ' + new TextDecoder().decode(r.stderr));
  return new TextDecoder().decode(r.stdout);
};
const targets: Record<string, string> = {};
async function plainCall(args: string[]) {
  const [what, a, b, c] = args;
  if (what === 'mount') { targets[a] = b; await sh('rmdir "$1" && btrfs subvolume create "$1"', b); }
  if (what === 'fork') { targets[b] = c; await sh('kill -STOP -- "-$3" 2>/dev/null || true; sync -f "$1"; btrfs subvolume snapshot "$1" "$2"; kill -CONT -- "-$3" 2>/dev/null || true', targets[a], c, String(group)); }
  if (what === 'remove') await sh('find "$1" -mindepth 1 -delete && rmdir "$1"', targets[a]);
}
let x = BigInt(seedArg) * 0x9e3779b97f4a7c15n % (1n << 64n) | 1n;
const rnd = (n: number) => { x ^= (x << 13n) & 0xffffffffffffffffn; x ^= x >> 7n; x ^= (x << 17n) & 0xffffffffffffffffn; return Number(x % BigInt(n)); };
const N = 8, root = S + '/chaos-' + id, state = root + '/state', env = { CARGO_TERM_COLOR: 'never', CARGO_NET_OFFLINE: 'true' };
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
await Deno.mkdir(root);
let daemon: Deno.ChildProcess;
const errors: string[] = [];
async function start() {
  if (plain) return;
  try { await Deno.remove(state + '/socket'); } catch { /* none */ }
  daemon = new Deno.Command(bin, { args: ['--state', state, 'daemon', '--idle', idle, '--upper-limit', limit], stdout: 'null', stderr: 'inherit' }).spawn();
  for (let i = 0; i < 1000; i++) { try { await Deno.stat(state + '/socket'); return; } catch { await sleep(10); } }
  throw new Error('daemon did not start');
}
async function call(...args: string[]) {
  if (plain) return await plainCall(args);
  const r = await new Deno.Command(bin, { args: ['--state', state, ...args] }).output();
  if (!r.success) throw new Error(args.join(' ') + ': ' + new TextDecoder().decode(r.stderr));
  return JSON.parse(new TextDecoder().decode(r.stdout));
}
type Values = { lib: number[]; script: number[]; text: number[] };
const lib = (i: number, v: number) => `${i ? `pub use c${i - 1}::sum as below;\n` : ''}pub const V: u32 = ${v};
pub fn text() -> &'static str { include_str!("text.txt") }
pub fn script() -> &'static str { env!("SCRIPT") }
pub fn sum() -> Vec<String> { let mut v = ${i ? 'below()' : 'Vec::new()'}; v.push(format!("{}/{}/{}", V, script(), text())); v }
${Array.from({ length: 60 }, (_, k) => `pub fn f${k}<T: std::fmt::Debug + Clone>(x: T) -> String { let mut m = std::collections::BTreeMap::new(); for i in 0..V { m.insert(i, format!("{:?}{}", x.clone(), i)); } format!("{:?}", m) }\npub fn g${k}() -> String { f${k}(${k}u64) + &f${k}("a") }`).join('\n')}
`;
async function edit(dir: string, v: Values, i: number, what: number) {
  const value = rnd(1e6);
  if (what === 0) { v.lib[i] = value; await Deno.writeTextFile(`${dir}/c${i}/src/lib.rs`, lib(i, value)); }
  if (what === 1) { v.script[i] = value; await Deno.writeTextFile(`${dir}/c${i}/script.txt`, String(value)); }
  if (what === 2) { v.text[i] = value; await Deno.writeTextFile(`${dir}/c${i}/src/text.txt`, String(value)); }
}
async function project(dir: string): Promise<Values> {
  const v: Values = { lib: [], script: [], text: [] };
  await Deno.mkdir(dir + '/app/src', { recursive: true });
  await Deno.writeTextFile(dir + '/Cargo.toml', '[workspace]\nresolver = "3"\nmembers = ["app", "c*"]\n');
  await Deno.writeTextFile(dir + '/app/Cargo.toml', '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2024"\n[dependencies]\nc7 = { path = "../c7" }\n');
  await Deno.writeTextFile(dir + '/app/src/main.rs', 'fn main() { println!("{}", c7::sum().join(",")); }\n');
  for (let i = 0; i < N; i++) {
    await Deno.mkdir(`${dir}/c${i}/src`, { recursive: true });
    await Deno.writeTextFile(`${dir}/c${i}/Cargo.toml`, `[package]\nname = "c${i}"\nversion = "0.1.0"\nedition = "2024"\n` + (i ? `[dependencies]\nc${i - 1} = { path = "../c${i - 1}" }\n` : ''));
    await Deno.writeTextFile(`${dir}/c${i}/build.rs`, 'fn main() { println!("cargo::rerun-if-changed=script.txt"); println!("cargo::rustc-env=SCRIPT={}", std::fs::read_to_string("script.txt").unwrap()); }\n');
    for (let k = 0; k < 3; k++) await edit(dir, v, i, k);
  }
  return v;
}
const expected = (v: Values) => v.lib.map((l, i) => `${l}/${v.script[i]}/${v.text[i]}`).join(',');
const cargo = (dir: string, main = false) => { const c = new Deno.Command('setsid', { args: ['cargo', 'build', '--bin', 'app'], cwd: dir, env, stdout: 'null', stderr: 'piped' }).spawn(); if (main) group = c.pid; return c; };
async function finish(dir: string, v: Values, what: string) {
  const r = await cargo(dir).output();
  const err = new TextDecoder().decode(r.stderr);
  if (!r.success && /E046[03]/.test(err) && what.endsWith(' in the fork')) { stale++; console.log(what, err.match(/E046[03]/)![0], 'second build'); return await finish(dir, v, what + ' (second build)'); }
  if (!r.success) throw new Error(what + ': build failed\n' + err.slice(-3000));
  const out = await new Deno.Command(dir + '/target/debug/app').output();
  const got = new TextDecoder().decode(out.stdout).trim();
  if (got !== expected(v)) throw new Error(what + ': WRONGLY FRESH\n got ' + got + '\nwant ' + expected(v) + '\n' + err.slice(-2000));
  return (err.match(/Compiling/g) ?? []).length;
}
await start();
let n = 0, name = 'w0', dir = root + '/w0';
let values = await project(dir);
await Deno.mkdir(dir + '/target');
await call('mount', name, dir + '/target');
let t0 = performance.now();
await finish(dir, values, 'first');
let typical = performance.now() - t0;
let took = typical;
const count: Record<string, number> = {};
const phase: Record<string, number> = { midBuild: 0, afterBuild: 0 };
for (let i = 0; i < Number(countArg); i++) {
  for (let k = 1 + rnd(3); k > 0; k--) await edit(dir, values, rnd(N), rnd(3));
  const action = ['kill', 'kill', 'powercut', 'fork', 'fork', 'forkfresh', 'flush', 'flushkill', 'gc', 'forkkill'][rnd(10)];
  const late = rnd(4) === 0;
  const child = cargo(dir, true);
  let ended = false;
  const building = group;
  const ending = child.output().then((o) => { ended = true; return o; });
  child.status.then(() => { took = took * 0.8 + 0.2 * (performance.now() - began); });
  const began = performance.now();
  await sleep(rnd(Math.max(50, Math.round(took * 1.05))));
  if (late) { await edit(dir, values, rnd(N), rnd(3)); await sleep(rnd(200)); }
  phase[ended ? 'afterBuild' : 'midBuild']++;
  count[action] = (count[action] ?? 0) + 1;
  if (action.startsWith('fork') && !ended) phase.midBuildForks = (phase.midBuildForks ?? 0) + 1;
  const what = `seed ${seedArg} step ${i} ${action} late=${late} ended=${ended}`;
  const crash = async () => { if (plain) { await new Deno.Command('kill', { args: ['-9', '--', '-' + building] }).output(); return; } daemon.kill('SIGKILL'); await daemon.status; };
  if (action === 'flush' || action === 'flushkill') {
    const f = call('flush', name).catch(() => {});
    if (action === 'flushkill') { await sleep(rnd(120)); await crash(); await ending; await start(); }
    await f;
  } else if (action === 'gc') await call('gc');
  else if (action === 'kill' || action === 'powercut') {
    if (action === 'powercut') { await call('flush', name); await sleep(rnd(300)); }
    await crash();
    await ending;
    if (action === 'powercut' && !plain) {
      const ws = `${state}/workspaces/${name}`;
      const files = [...Deno.readDirSync(ws)].map((e) => e.name);
      if (!files.includes('snapshot')) for (const f of files) if (f.startsWith('log.')) await Deno.remove(ws + '/' + f);
    }
    await start();
  } else {
    const child = 'w' + ++n, to = root + '/' + child;
    await Deno.mkdir(to);
    const copy = async () => {
      const cp = await new Deno.Command('sh', { args: ['-c', `cd "$1" && tar --format=posix --exclude=./target -cf - . | tar ${action === 'forkfresh' ? '-m ' : ''}-C "$2" -xf -`, 'sh', dir, to] }).output();
      if (!cp.success) throw new Error('copy');
    };
    if (rnd(2)) { await copy(); await call('fork', name, child, to + '/target'); } else { await call('fork', name, child, to + '/target'); await copy(); }
    const theirs = structuredClone(values);
    if (action === 'forkkill') { await sleep(rnd(150)); await crash(); await ending; await start(); }
    if (rnd(2)) await edit(to, theirs, rnd(N), rnd(3));
    await finish(to, theirs, what + ' in the fork');
    const [keep, drop] = rnd(2) ? [name, child] : [child, name];
    await ending;
    await finish(dir, values, what + ' in the parent');
    await finish(to, theirs, what + ' in the fork again');
    await call('remove', drop);
    if (keep === child) { name = child; dir = to; values = theirs; }
    await call('gc');
    await Deno.remove(root + '/' + drop, { recursive: true });
  }
  await ending;
  t0 = performance.now();
  await finish(dir, values, what);
  if (i % 10 === 0) { await finish(dir, values, what + ' twice'); }
  if (i % 25 === 0) console.log(i, JSON.stringify(count), JSON.stringify(phase));
}
console.log('OK', seedArg, 'rejected by rustc', stale, JSON.stringify(count), JSON.stringify(phase), 'typical', Math.round(typical));
await call('unmount', name);
if (plain) Deno.exit(0);
daemon!.kill('SIGTERM');
await daemon!.status;
