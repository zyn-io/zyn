import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

export const here = dirname(fileURLToPath(import.meta.url));
export const repo = join(here, '..', '..', '..');

/// The fixture `zynzapd/tests/object_vectors_are_pinned.rs` holds Rust to.
export const rustVectors = JSON.parse(readFileSync(join(repo, 'apps/nap-web/tests/object-vectors.json'), 'utf8'));

export const fill = (b: number) => new Uint8Array(32).fill(b);
