// Prints the CHANGELOG.md entries of one version, without the version's heading, for the
// notes of its GitHub release. It prints nothing when the version has no entry, because a
// release with only documentation or internal changes does not get one.
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const CHANGELOG = join(dirname(fileURLToPath(import.meta.url)), '..', 'CHANGELOG.md'),
      // The heading of a version entry, as conventional-changelog writes it.
      VERSION_HEADING = /^#+ \[?(\d+\.\d+\.\d+[^\]\s]*)/,
      LINK_DEFINITION = /^\[[^\]]+\]: /;

function listEntryLines(lines, version) {
   const start = lines.findIndex((line) => { return line.match(VERSION_HEADING)?.[1] === version; });

   if (start === -1) {
      return [];
   }

   const rest = lines.slice(start + 1),
         end = rest.findIndex((line) => { return VERSION_HEADING.test(line) || LINK_DEFINITION.test(line); });

   return end === -1 ? rest : rest.slice(0, end);
}

const version = (process.argv[2] ?? '').replace(/^v/, '');

if (!version) {
   console.error('Usage: node scripts/get-release-notes.mjs <version>');
   process.exit(1);
}

const notes = listEntryLines(readFileSync(CHANGELOG, 'utf-8').split('\n'), version).join('\n').trim();

if (notes) {
   console.info(notes);
}
