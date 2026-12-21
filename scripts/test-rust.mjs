#!/usr/bin/env node
// Runs the Rust tests of src-tauri quickly and away from the live library.
//
//   npm run test:rust -- <filter> [<filter> ...] [--bins] [--integration] [--check]
//   npm run test:rust:all
//   node scripts/test-rust.mjs --partitions [--partition <name>[,<name>...]]
//   node scripts/test-rust.mjs --verify-partitions
//
// Tests run under cargo-nextest, each in a process of its own and many at
// once. Without nextest a filtered run falls back to single-threaded
// `cargo test`, and --all to the 13 disjoint `cargo test` partitions below.
//
// Code compiles in the caller's environment, so cargo, rustup and sccache keep
// their toolchains and caches. Tests then run with HOME, USERPROFILE, APPDATA,
// LOCALAPPDATA, the XDG folders and the temp folder inside a throwaway sandbox
// that is removed when the run ends, and git reads the sandbox's own global
// config instead of the developer's. On Windows `dirs::home_dir()` asks the
// shell for the profile folder and ignores HOME and USERPROFILE, so there the
// test overrides in `central_repo` are what keep a test off
// `~/.skills-manager`.
import { spawn, spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { join } from 'node:path';

const USAGE = `Usage:
  node scripts/test-rust.mjs <filter> [<filter> ...] [--bins] [--integration] [--check]
      Lib tests whose names contain any filter (--bins: CLI tests too,
      --integration: the src-tauri/tests integration tests too).
      --check also runs \`cargo check --all-targets\` first.
  node scripts/test-rust.mjs --all
      Every lib, bin, integration and doc test: the pre-merge gate.
  node scripts/test-rust.mjs --partitions [--partition <name>[,<name>...]]
      The gate as 13 disjoint \`cargo test\` partitions plus bins,
      integration and doc, for a machine without cargo-nextest.
      --partition runs only the named ones.
  node scripts/test-rust.mjs --verify-partitions
      Checks that the 13 partitions hold every lib test exactly once.
  --dry-run prints the cargo commands of a run without running them.`;

const MANIFEST_ARGS = ['--manifest-path', 'src-tauri/Cargo.toml'];
const INTEGRATION_TESTS = ['--test', '*'];
const ALL_TEST_TARGETS = ['--lib', '--bins', ...INTEGRATION_TESTS];
const SINGLE_THREADED = ['--test-threads=1'];

const BACKUP_HEALTH_FIRST_HALF = ['a', 'b', 'c', 'd', 'e', 'f'].map(
  (letter) => `core::backup_health::cli_tests::${letter}`,
);
const BACKUP_IDENTITY_FIRST_HALF = [
  'core::backup_identity::http_auth_server::',
  'core::backup_identity::tests::a',
];

// The lib split verified in the Wave 3B integration gate: no partition runs
// longer than about 300s, and the ones whose tests share process-wide state
// run single-threaded. Filters and skips match test names as substrings, as
// libtest does.
const NAMED_LIB_PARTITIONS = [
  {
    name: 'P1',
    filters: ['core::merge::', 'commands::skills::', 'core::audit_policy::', 'core::git_fetcher::'],
  },
  {
    name: 'P2',
    filters: [
      'core::git_backup::',
      'core::skill_update_merge::',
      'core::agent_runner::',
      'core::auto_round_state::',
    ],
  },
  { name: 'P3a', filters: ['commands::projects::', 'core::app_state::'] },
  { name: 'P3b1', filters: BACKUP_HEALTH_FIRST_HALF },
  { name: 'P3b2', filters: ['core::backup_health::'], skips: BACKUP_HEALTH_FIRST_HALF },
  { name: 'P3c1', filters: BACKUP_IDENTITY_FIRST_HALF },
  { name: 'P3c2', filters: ['core::backup_identity::'], skips: BACKUP_IDENTITY_FIRST_HALF },
  { name: 'P3d', filters: ['core::sync_engine::', 'core::baseline::', 'core::skill_metadata::'] },
  { name: 'P_hr_legacy', filters: ['core::health_report::tests::legacy::'], serial: true },
  {
    name: 'P_hr_rest',
    filters: ['core::health_report::'],
    skips: ['core::health_report::tests::legacy::'],
    serial: true,
  },
  { name: 'P5', filters: ['core::central_repo::'], serial: true },
  { name: 'P6', filters: ['core::sync_metadata::'], serial: true },
];

// P4 holds every lib test the partitions above do not name.
const LIB_PARTITIONS = [
  ...NAMED_LIB_PARTITIONS,
  {
    name: 'P4',
    filters: [],
    skips: outermost(NAMED_LIB_PARTITIONS.flatMap((partition) => partition.filters)),
  },
].map((partition) => ({ skips: [], serial: false, ...partition }));

const OTHER_PARTITIONS = [
  // The CLI tests set a process-global base-dir override.
  { name: 'bins', args: ['test', ...MANIFEST_ARGS, '--bins', '--', ...SINGLE_THREADED] },
  { name: 'integration', args: ['test', ...MANIFEST_ARGS, '--test', '*'] },
  { name: 'doc', args: ['test', ...MANIFEST_ARGS, '--doc'] },
];

const PARTITION_NAMES = [...LIB_PARTITIONS, ...OTHER_PARTITIONS].map((partition) => partition.name);

let interrupted = false;

/** The prefixes no other prefix in the list already covers. */
function outermost(prefixes) {
  return [...new Set(prefixes)].filter(
    (prefix) => !prefixes.some((other) => other !== prefix && prefix.startsWith(other)),
  );
}

function parseArgs(argv) {
  const options = {
    filters: [],
    bins: false,
    integration: false,
    check: false,
    all: false,
    partitions: false,
    only: [],
    verifyPartitions: false,
    dryRun: false,
  };

  for (let index = 0; index < argv.length; index++) {
    const arg = argv[index];
    switch (arg) {
      case '--bins':
        options.bins = true;
        break;
      case '--integration':
        options.integration = true;
        break;
      case '--check':
        options.check = true;
        break;
      case '--all':
        options.all = true;
        break;
      case '--partitions':
        options.partitions = true;
        break;
      case '--partition': {
        const names = argv[++index];
        if (!names || names.startsWith('-')) return { error: '--partition needs a partition name' };
        options.partitions = true;
        options.only.push(...names.split(',').filter(Boolean));
        break;
      }
      case '--verify-partitions':
        options.verifyPartitions = true;
        break;
      case '--dry-run':
        options.dryRun = true;
        break;
      case '-h':
      case '--help':
        return { help: true };
      default:
        if (arg.startsWith('-')) return { error: `unknown option ${arg}` };
        options.filters.push(arg);
    }
  }

  const unknown = options.only.filter((name) => !PARTITION_NAMES.includes(name));
  if (unknown.length > 0) {
    return { error: `unknown partition ${unknown.join(', ')}; known: ${PARTITION_NAMES.join(', ')}` };
  }
  const sweeps = [options.all, options.partitions, options.verifyPartitions].filter(Boolean).length;
  if (sweeps > 1) return { error: 'choose one of --all, --partitions and --verify-partitions' };
  if (sweeps === 1 && options.filters.length > 0) {
    return { error: 'test filters only apply to a targeted run, not to a sweep' };
  }
  if (sweeps === 0 && options.filters.length === 0 && !options.check) {
    return { error: 'pass a test filter, --check, or a sweep such as --all' };
  }
  return { options };
}

function nextestVersion() {
  const result = spawnSync('cargo', ['nextest', '--version'], { encoding: 'utf8' });
  return result.status === 0 ? result.stdout.split('\n')[0].trim() : null;
}

/** Compiles in the caller's environment; a failure ends the run. */
function buildStep(label, args) {
  return { label, args, kind: 'build' };
}

/** Runs tests in the sandbox; a failure is reported and the run goes on. */
function testStep(label, args, { requireTests = false } = {}) {
  return { label, args, kind: 'test', requireTests };
}

/** Lists the lib tests in the sandbox and checks the partition split. */
function verifyStep() {
  return {
    label: 'verify partitions',
    args: ['test', ...MANIFEST_ARGS, '--lib', '--', '--list'],
    kind: 'verify',
  };
}

function libPartitionArgs({ filters, skips, serial }) {
  return [
    'test',
    ...MANIFEST_ARGS,
    '--lib',
    '--',
    ...filters,
    ...skips.flatMap((skip) => ['--skip', skip]),
    ...(serial ? SINGLE_THREADED : []),
  ];
}

function targetedPlan({ filters, bins, integration, check }, hasNextest) {
  const targets = ['--lib', ...(bins ? ['--bins'] : []), ...(integration ? INTEGRATION_TESTS : [])];
  const steps = [];

  if (check) steps.push(buildStep('check', ['check', ...MANIFEST_ARGS, '--all-targets']));
  if (filters.length === 0) return steps;

  if (hasNextest) {
    steps.push(buildStep('compile', ['nextest', 'run', ...MANIFEST_ARGS, ...targets, '--no-run']));
    steps.push(
      testStep('nextest', [
        'nextest',
        'run',
        ...MANIFEST_ARGS,
        ...targets,
        '--no-tests=fail',
        '--',
        ...filters,
      ]),
    );
  } else {
    steps.push(buildStep('compile', ['test', ...MANIFEST_ARGS, ...targets, '--no-run']));
    steps.push(
      testStep('cargo test', ['test', ...MANIFEST_ARGS, ...targets, '--', ...filters, ...SINGLE_THREADED], {
        requireTests: true,
      }),
    );
  }
  return steps;
}

function fullPlan() {
  return [
    buildStep('compile', ['nextest', 'run', ...MANIFEST_ARGS, ...ALL_TEST_TARGETS, '--no-run']),
    // Only slow and failing tests get a line, so the summary stays in view.
    testStep('nextest', ['nextest', 'run', ...MANIFEST_ARGS, ...ALL_TEST_TARGETS, '--status-level', 'slow']),
    // nextest does not run doctests.
    testStep('doctests', ['test', ...MANIFEST_ARGS, '--doc']),
  ];
}

function partitionPlan(only) {
  const wanted = (name) => only.length === 0 || only.includes(name);
  return [
    buildStep('compile', ['test', ...MANIFEST_ARGS, ...ALL_TEST_TARGETS, '--no-run']),
    verifyStep(),
    ...LIB_PARTITIONS.filter(({ name }) => wanted(name)).map((partition) =>
      testStep(partition.name, libPartitionArgs(partition)),
    ),
    ...OTHER_PARTITIONS.filter(({ name }) => wanted(name)).map(({ name, args }) => testStep(name, args)),
  ];
}

function verifyPlan() {
  return [buildStep('compile', ['test', ...MANIFEST_ARGS, '--lib', '--no-run']), verifyStep()];
}

// The global git config of the sandbox. Moving HOME hides the developer's own,
// which leaves Git for Windows' system defaults, and two of those change what a
// test sees: `core.autocrlf=true` rewrites line endings the tests expect
// untouched (a test that wants CRLF sets it on its own repository), and
// `credential.helper=manager` sends a test's HTTP login to Git Credential
// Manager and the real Windows credential store. An empty helper clears every
// helper configured before it.
const SANDBOX_GIT_CONFIG = '[core]\n\tautocrlf = false\n[credential]\n\thelper =\n';

/** A fresh folder per run, so no test sees another run's files or the real profile's. */
function createSandbox() {
  const root = mkdtempSync(join(tmpdir(), `sm-rust-test-${process.pid}-`));
  const home = join(root, 'home');
  const sandbox = {
    root,
    home,
    // Laid out as a Windows profile: the shell derives the AppData known
    // folders from USERPROFILE and reports none when the folder is missing.
    appData: join(home, 'AppData', 'Roaming'),
    localAppData: join(home, 'AppData', 'Local'),
    temp: join(root, 'temp'),
  };
  for (const dir of [sandbox.appData, sandbox.localAppData, sandbox.temp]) {
    mkdirSync(dir, { recursive: true });
  }
  writeFileSync(join(home, '.gitconfig'), SANDBOX_GIT_CONFIG);
  return sandbox;
}

function sandboxEnv(sandbox) {
  const realHome = homedir();
  const overrides = {
    // Pinned before HOME moves: rustup and cargo find their homes through it.
    CARGO_HOME: process.env.CARGO_HOME || join(realHome, '.cargo'),
    RUSTUP_HOME: process.env.RUSTUP_HOME || join(realHome, '.rustup'),
    // Empty turns off any wrapper from cargo config too. A compiler cache
    // started in here would outlive the sandbox and point into it, and cargo
    // keeps a failed rustc probe in target/.rustc_info.json for later builds.
    RUSTC_WRAPPER: '',
    HOME: sandbox.home,
    USERPROFILE: sandbox.home,
    APPDATA: sandbox.appData,
    LOCALAPPDATA: sandbox.localAppData,
    XDG_CONFIG_HOME: join(sandbox.home, '.config'),
    XDG_DATA_HOME: join(sandbox.home, '.local', 'share'),
    XDG_STATE_HOME: join(sandbox.home, '.local', 'state'),
    XDG_CACHE_HOME: join(sandbox.home, '.cache'),
    CODEX_HOME: join(sandbox.home, '.codex'),
    TMP: sandbox.temp,
    TEMP: sandbox.temp,
    TMPDIR: sandbox.temp,
  };

  // Windows names are case-insensitive: drop `Temp` as well as `TEMP`, or the
  // child would see two values.
  const fold = (name) => (process.platform === 'win32' ? name.toUpperCase() : name);
  const overridden = new Set(Object.keys(overrides).map(fold));
  const inherited = Object.entries(process.env).filter(([name]) => !overridden.has(fold(name)));
  return { ...Object.fromEntries(inherited), ...overrides };
}

function removeSandbox(root) {
  try {
    // fs.rm removes a symlink or junction without entering it, so nothing a
    // test linked to outside the sandbox is touched.
    rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  } catch (error) {
    console.warn(`test-rust: could not remove the test sandbox ${root}: ${error.message}`);
  }
}

const ANSI_ESCAPE = /\u001b\[[0-9;]*m/g;

function forwardLines(stream, sink, onLine) {
  let partial = '';
  stream.setEncoding('utf8');
  stream.on('data', (chunk) => {
    sink?.write(chunk);
    const lines = (partial + chunk).split(/\r?\n/);
    partial = lines.pop();
    for (const line of lines) onLine(line.replace(ANSI_ESCAPE, ''));
  });
  stream.on('end', () => {
    if (partial) onLine(partial.replace(ANSI_ESCAPE, ''));
  });
}

/**
 * Runs cargo with its output passed through (stdout only when `echo` is set)
 * and hands every output line to `onLine`. Resolves with the exit code once
 * cargo has exited.
 */
function runCargo(args, env, { echo = true, onLine = () => {} } = {}) {
  return new Promise((resolve) => {
    const child = spawn('cargo', args, { env, stdio: ['inherit', 'pipe', 'pipe'] });
    forwardLines(child.stdout, echo ? process.stdout : null, onLine);
    forwardLines(child.stderr, process.stderr, onLine);
    child.on('error', (error) => {
      console.error(`test-rust: cannot run cargo: ${error.message}`);
      resolve(127);
    });
    child.on('close', (code) => resolve(code ?? 1));
  });
}

const NEXTEST_SUMMARY = /^\s*Summary \[/;
const LIBTEST_RESULT =
  /test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out/;

function parseLibtestResult(line) {
  const match = LIBTEST_RESULT.exec(line);
  if (!match) return null;
  const [, , passed, failed, ignored] = match;
  return { passed: Number(passed), failed: Number(failed), ignored: Number(ignored) };
}

async function runTestStep(step, env) {
  // nextest ends with one Summary line. The libtest result lines in its output
  // come from the captured output of failed tests, not from the run.
  const summaryLine = step.args[0] === 'nextest' ? NEXTEST_SUMMARY : LIBTEST_RESULT;
  const summary = [];
  const code = await runCargo(step.args, env, {
    onLine: (line) => {
      if (summaryLine.test(line)) summary.push(line.trim());
    },
  });

  if (code === 0 && step.requireTests) {
    const ran = summary
      .map(parseLibtestResult)
      .filter(Boolean)
      .reduce((total, result) => total + result.passed + result.failed + result.ignored, 0);
    if (ran === 0) return { ok: false, summary: [...summary, 'no test matched the filters'] };
  }
  return { ok: code === 0, summary };
}

/** Which lib partitions select `name`, by libtest's filter and --skip rules. */
function owningPartitions(name) {
  return LIB_PARTITIONS.filter(({ filters, skips }) => {
    const filtered = filters.length === 0 || filters.some((filter) => name.includes(filter));
    return filtered && !skips.some((skip) => name.includes(skip));
  });
}

async function runVerifyStep(step, env) {
  const testNames = [];
  const code = await runCargo(step.args, env, {
    echo: false,
    onLine: (line) => {
      const match = /^(.+): test$/.exec(line);
      if (match) testNames.push(match[1]);
    },
  });
  if (code !== 0 || testNames.length === 0) {
    return { ok: false, summary: [`could not list the lib tests (exit ${code})`] };
  }

  const counts = new Map(LIB_PARTITIONS.map(({ name }) => [name, 0]));
  const overlaps = [];
  const omissions = [];
  for (const testName of testNames) {
    const owners = owningPartitions(testName);
    if (owners.length === 0) omissions.push(testName);
    if (owners.length > 1) overlaps.push(`${testName} (${owners.map(({ name }) => name).join(', ')})`);
    for (const { name } of owners) counts.set(name, counts.get(name) + 1);
  }

  console.log('\ntest-rust: lib partitions');
  for (const [name, count] of counts) console.log(`  ${name.padEnd(12)} ${String(count).padStart(5)}`);
  for (const overlap of overlaps) console.log(`  overlap: ${overlap}`);
  for (const omission of omissions) console.log(`  omitted: ${omission}`);

  const partitioned = [...counts.values()].reduce((total, count) => total + count, 0);
  return {
    ok: overlaps.length === 0 && omissions.length === 0,
    summary: [
      `${testNames.length} lib tests listed, ${partitioned} partitioned: ` +
        `${overlaps.length} overlaps, ${omissions.length} omissions`,
    ],
  };
}

async function runSteps(steps, testEnv) {
  const results = [];
  for (const step of steps) {
    if (interrupted) break;
    console.log(`\ntest-rust: ${step.label}: cargo ${formatArgs(step.args)}`);

    const started = performance.now();
    let outcome;
    if (step.kind === 'build') outcome = { ok: (await runCargo(step.args, process.env)) === 0, summary: [] };
    else if (step.kind === 'verify') outcome = await runVerifyStep(step, testEnv);
    else outcome = await runTestStep(step, testEnv);
    results.push({ step, ...outcome, seconds: (performance.now() - started) / 1000 });

    if (!outcome.ok && step.kind !== 'test') break;
  }
  return results;
}

function formatArgs(args) {
  return args.map((arg) => (/[\s*]/.test(arg) ? `"${arg}"` : arg)).join(' ');
}

function printSummary(results, totalSeconds) {
  console.log('\ntest-rust: summary');
  for (const { step, ok, seconds, summary } of results) {
    const where = step.kind === 'build' ? 'caller env' : 'sandbox';
    console.log(
      `  ${step.label.padEnd(18)} ${seconds.toFixed(1).padStart(7)}s  ${ok ? 'ok    ' : 'FAILED'}  ${where}`,
    );
    for (const line of summary) console.log(`      ${line}`);
  }

  const libtest = results
    .flatMap(({ summary }) => summary.map(parseLibtestResult))
    .filter(Boolean)
    .reduce(
      (total, result) => ({
        passed: total.passed + result.passed,
        failed: total.failed + result.failed,
        ignored: total.ignored + result.ignored,
      }),
      { passed: 0, failed: 0, ignored: 0 },
    );
  if (libtest.passed + libtest.failed + libtest.ignored > 0) {
    console.log(
      `  cargo test totals: ${libtest.passed} passed, ${libtest.failed} failed, ${libtest.ignored} ignored`,
    );
  }
  console.log(`  wall clock         ${totalSeconds.toFixed(1).padStart(7)}s`);
}

function planRun(options) {
  if (options.verifyPartitions) return { steps: verifyPlan() };
  if (options.partitions) return { steps: partitionPlan(options.only) };

  const nextest = nextestVersion();
  if (options.all) {
    if (nextest) return { runner: nextest, steps: fullPlan() };
    return {
      runner: 'cargo-nextest not found: running the cargo test partitions instead',
      steps: partitionPlan([]),
    };
  }
  const fallback = 'cargo-nextest not found: running single-threaded cargo test instead';
  return {
    runner: options.filters.length > 0 ? (nextest ?? fallback) : undefined,
    steps: targetedPlan(options, Boolean(nextest)),
  };
}

async function main() {
  const parsed = parseArgs(process.argv.slice(2));
  if (parsed.help) {
    console.log(USAGE);
    return 0;
  }
  if (parsed.error) {
    console.error(`test-rust: ${parsed.error}\n\n${USAGE}`);
    return 2;
  }

  const { runner, steps } = planRun(parsed.options);
  if (runner) console.log(`test-rust: ${runner}`);
  if (parsed.options.dryRun) {
    for (const step of steps) {
      const where = step.kind === 'build' ? 'caller env' : 'sandbox   ';
      console.log(`${where}  ${step.label}: cargo ${formatArgs(step.args)}`);
    }
    return 0;
  }

  // Ctrl+C reaches cargo as well, which stops its tests and exits. Wait for
  // that rather than dying first, so the sandbox is still removed.
  process.on('SIGINT', () => {
    interrupted = true;
  });

  const needsSandbox = steps.some((step) => step.kind !== 'build');
  const sandbox = needsSandbox ? createSandbox() : null;
  if (sandbox) console.log(`test-rust: test sandbox ${sandbox.root}`);

  const started = performance.now();
  try {
    const results = await runSteps(steps, sandbox ? sandboxEnv(sandbox) : process.env);
    printSummary(results, (performance.now() - started) / 1000);
    if (interrupted) return 130;
    const passed = results.length === steps.length && results.every(({ ok }) => ok);
    return passed ? 0 : 1;
  } finally {
    if (sandbox) removeSandbox(sandbox.root);
  }
}

process.exitCode = await main();
