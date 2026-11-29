// A release has one version, which the root package.json holds so that the release
// commands of @silvermine/standardization can bump it. npm runs this script as the
// `version` lifecycle script, after it bumps the root package.json and before it commits.
// The script gives the same version to the crates and to the npm package, and stages
// the files for the commit.
//
// With `--check`, it changes nothing. It fails when a file has a different version, or,
// with `--check <tag>`, when the tag is not `v` and the version.
import { readFileSync, writeFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..'),
      CARGO_MANIFEST = 'Cargo.toml',
      CARGO_LOCK = 'Cargo.lock',
      NODE_PACKAGE = 'crates/quarry-node/package.json',
      PUBLISHED_CRATE = 'silvermine-quarry',
      WORKSPACE_VERSION = /(\[workspace\.package\][^[]*?\nversion = ")([^"]+)(")/;

function readText(file) {
   return readFileSync(join(ROOT, file), 'utf-8');
}

function readJson(file) {
   return JSON.parse(readText(file));
}

function getCargoVersion() {
   const match = readText(CARGO_MANIFEST).match(WORKSPACE_VERSION);

   if (!match) {
      throw new Error(`${CARGO_MANIFEST} has no version in [workspace.package]`);
   }

   return match[2];
}

function getLockedVersion() {
   const lock = readText(CARGO_LOCK),
         match = lock.match(new RegExp(`\\[\\[package\\]\\]\\nname = "${PUBLISHED_CRATE}"\\nversion = "([^"]+)"`));

   return match ? match[1] : undefined;
}

function listVersions() {
   return {
      'package.json': readJson('package.json').version,
      [CARGO_MANIFEST]: getCargoVersion(),
      [CARGO_LOCK]: getLockedVersion(),
      [NODE_PACKAGE]: readJson(NODE_PACKAGE).version,
   };
}

function checkVersions(tag) {
   const versions = listVersions(),
         expected = versions['package.json'];

   const problems = Object.entries(versions)
      .filter(([ , version ]) => { return version !== expected; })
      .map(([ file, version ]) => { return `${file} has ${version}, not ${expected}`; });

   if (tag && tag !== `v${expected}`) {
      problems.push(`the tag ${tag} is not v${expected}`);
   }

   if (problems.length > 0) {
      console.error(`The release versions do not agree: ${problems.join('; ')}.`);
      process.exit(1);
   }

   console.info(`Every release file has version ${expected}.`);
}

function syncVersions() {
   const version = readJson('package.json').version,
         nodePackage = readJson(NODE_PACKAGE),
         manifest = readText(CARGO_MANIFEST).replace(WORKSPACE_VERSION, `$1${version}$3`);

   writeFileSync(join(ROOT, CARGO_MANIFEST), manifest);
   writeFileSync(join(ROOT, NODE_PACKAGE), `${JSON.stringify({ ...nodePackage, version }, null, 3)}\n`);
   execFileSync('cargo', [ 'update', '--workspace' ], { cwd: ROOT, stdio: 'inherit' });
   execFileSync('git', [ 'add', CARGO_MANIFEST, CARGO_LOCK, NODE_PACKAGE ], { cwd: ROOT, stdio: 'inherit' });
   checkVersions();
}

const checkIndex = process.argv.indexOf('--check');

if (checkIndex === -1) {
   syncVersions();
} else {
   checkVersions(process.argv[checkIndex + 1]);
}
