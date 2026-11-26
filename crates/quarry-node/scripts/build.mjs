// Builds the binding for this machine, and with `--linux` what a Lambda function needs:
// the binding for Linux x64 and the Lambda hosts' `bootstrap`. It copies each into the
// package under the name the package ships it by.
import { chmodSync, copyFileSync, mkdirSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const PACKAGE = join(dirname(fileURLToPath(import.meta.url)), '..'),
      // Cargo resolves a relative CARGO_TARGET_DIR against the directory it runs in,
      // which here is the package.
      TARGET = resolve(PACKAGE, process.env.CARGO_TARGET_DIR ?? '../../target'),
      HOST = `${process.platform}-${process.arch}`,
      LINUX_HOST = 'linux-x64',
      LINUX_TARGET = 'x86_64-unknown-linux-gnu',
      LINUX_BINDING = 'quarry-node.linux-x64-gnu.node',
      BOOTSTRAP = 'lambda/bootstrap',
      EXECUTABLE = 0o755;

// The library each host builds, and the name index.js loads it by.
const HOST_BUILDS = {
   'darwin-arm64': [ 'release/libquarry_node.dylib', 'quarry-node.darwin-arm64.node' ],
   [LINUX_HOST]: [ 'release/libquarry_node.so', LINUX_BINDING ],
};

// The panic messages of a dependency hold the paths of its source files. Without these,
// a binary names the home folder of the machine that built it.
const CARGO_HOME = process.env.CARGO_HOME ?? join(homedir(), '.cargo'),
      RUSTUP_HOME = process.env.RUSTUP_HOME ?? join(homedir(), '.rustup'),
      REMAPS = `--remap-path-prefix=${CARGO_HOME}=/cargo --remap-path-prefix=${RUSTUP_HOME}=/rustup`;

function cargo(args, crates) {
   const packages = crates.flatMap((crate) => { return [ '-p', crate ]; }),
         env = { ...process.env, RUSTFLAGS: `${process.env.RUSTFLAGS ?? ''} ${REMAPS}`.trim() };

   execFileSync('cargo', [ ...args, '--release', ...packages ], { cwd: PACKAGE, stdio: 'inherit', env });
}

function ship(built, shipped) {
   const destination = join(PACKAGE, shipped);

   mkdirSync(dirname(destination), { recursive: true });
   copyFileSync(join(TARGET, built), destination);
   chmodSync(destination, EXECUTABLE);
}

// On Linux x64 the host's own toolchain builds the Lambda hosts, against the host's glibc.
function buildLambdaHostsNatively() {
   cargo([ 'build' ], [ 'quarry-lambda' ]);
   ship('release/bootstrap', BOOTSTRAP);
}

function crossBuildForLinux() {
   // glibc 2.28 is old enough for every Lambda runtime this package supports.
   cargo([ 'zigbuild', '--target', `${LINUX_TARGET}.2.28` ], [ 'quarry-node', 'quarry-lambda' ]);
   ship(`${LINUX_TARGET}/release/libquarry_node.so`, LINUX_BINDING);
   ship(`${LINUX_TARGET}/release/bootstrap`, BOOTSTRAP);
}

if (!HOST_BUILDS[HOST]) {
   throw new Error(`There is no build of @silvermine/quarry for ${HOST}`);
}

cargo([ 'build' ], [ 'quarry-node' ]);
ship(...HOST_BUILDS[HOST]);

// The package ships the repository's license.
copyFileSync(join(PACKAGE, '../../LICENSE'), join(PACKAGE, 'LICENSE'));

if (process.argv.includes('--linux')) {
   const buildForLinux = HOST === LINUX_HOST ? buildLambdaHostsNatively : crossBuildForLinux;

   buildForLinux();
}
