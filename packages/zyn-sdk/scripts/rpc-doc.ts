import { RPC_METHODS, type Door } from '../src/rpc-methods.ts';

const doorText: Record<Door, string> = {
  public: 'public',
  holder: 'holder (signed frame)',
  operator: 'operator token, not for apps',
  forwarded: 'forwarded to another service',
};

export function renderRpcDoc(): string {
  const out: string[] = [];
  out.push(`# Zyn node RPC reference

Generated from \`packages/zyn-sdk/src/rpc-methods.ts\`, which a test checks against
\`zynzapd/src/bin/zyn-object-node.rs\`: every method the node serves and every request field it reads is
listed here, and nothing else. Regenerate with \`node packages/zyn-sdk/scripts/gen-rpc-doc.ts\`.

## Request and response

POST a JSON body to the node. The node reads request fields from the **top level** of the body, not from
\`params\`:

\`\`\`json
{ "jsonrpc": "2.0", "id": "any-string", "method": "zyn_claims", "ids": "ab..,cd.." }
\`\`\`

The answer is \`{ "jsonrpc": "2.0", "id": <the id you sent>, "result": ... }\` or
\`{ "jsonrpc": "2.0", "id": ..., "error": { "code": -32600, "message": "..." } }\`. Check the id; the SDK does.
A browser page should send the body as \`text/plain\` so the request needs no CORS preflight.
The node limits a request to 256 KiB and a connection to 15 seconds. A gateway in front may answer 429 or 503
before the chain sees the request; sending again is safe.

Amounts are 18-decimal fixed point ("WAD"); the node prints them as decimal strings of the raw integer, and the
SDK reads them as \`bigint\`. Hashes, accounts, assets and ids are 32-byte values in lower-case hex.

Methods not listed below are refused with an error that names what the chain does serve.

## Doors

| Door | Meaning |
|---|---|
| public | Anyone may call it. |
| holder | \`zyn_submitSigned\`: needs a frame signed by the account the intent acts for. |
| operator | Needs \`ZYN_SUBMIT_TOKEN\`. Apps never hold it. |
| forwarded | The node passes it on to another service on its host. |

## What the holder door refuses beyond the VM

These are inclusion rules, not consensus. \`doorProblem\` and the client check the first two before signing.

- A note ciphertext longer than 144 bytes.
- A frame valid for more than 1,440 epochs past the current one. Nap signs for 100; the SDK defaults to 100.
- More than 12 intents from one account in one epoch.
- Registrations and launches or curves that put nothing up draw on a free budget per epoch (32 in all, 4 per
  client); a first registration for an account with a deposit waiting has its own lane.
- A listing priced above 10^15 whole units; a registration that changes nothing.
- A replayed frame, or the same signed action sent again: "already applied".
- Whatever is open while the node has halted: it refuses every intent until an operator restarts it. Reads keep working.

## Methods
`);
  out.push('| Method | Door | SDK |\n|---|---|---|');
  for (const [m, d] of Object.entries(RPC_METHODS)) out.push(`| [\`${m}\`](#${m.toLowerCase()}) | ${doorText[d.door]} | ${d.sdk ? `\`${d.sdk}\`` : ''} |`);
  out.push('');
  for (const [m, d] of Object.entries(RPC_METHODS)) {
    out.push(`### ${m}\n`);
    out.push(`${d.summary}\n`);
    out.push(`Door: ${doorText[d.door]}.\n`);
    const ps = Object.entries(d.params);
    if (ps.length) {
      out.push('| Field | Meaning |\n|---|---|');
      for (const [k, v] of ps) out.push(`| \`${k}\` | ${v} |`);
      out.push('');
    } else out.push('No request fields.\n');
    out.push(`Result: ${d.result}\n`);
  }
  return out.join('\n');
}
