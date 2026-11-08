// Writes docs/RPC.md from src/rpc-methods.ts. `node scripts/gen-rpc-doc.ts`.
import { writeFileSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { renderRpcDoc } from './rpc-doc.ts';

const root = join(dirname(fileURLToPath(import.meta.url)), '..', '..', '..');
writeFileSync(join(root, 'docs', 'RPC.md'), renderRpcDoc());
console.log('wrote docs/RPC.md');
