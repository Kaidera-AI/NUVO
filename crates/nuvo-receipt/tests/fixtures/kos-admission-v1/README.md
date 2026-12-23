# Synthetic admission inputs

Inputs for the tests of a run that a host (KOS) starts over `nuvo rpc`. All identities, digests, times and credentials here are made up; every credential marker is inert.

| File | What it is for |
|---|---|
| `admitted-turn.json` | a matching authority record with its bootstrap and turn messages |
| `stale-generation.json`, `wrong-claim.json` | the same, with one wrong value: must be refused before any call to a model |
| `lost-ack-replay.json`, `changed-input-replay.json` | a command sent again after its answer was lost, and the same command with a changed input |
| `interrupt.json` | a stop while a call is open and others wait |
| `forged-resume-reference.json` | an original receipt with changed references, bytes and lease: apply one change per run |
| `sink-canaries.json` | marker values that must not appear in messages, journal, errors or receipts |
| `boundary-cases.json` | withdrawn authority, crash points, late stops and reading a receipt back |

The request objects are the messages on the wire. `trusted_admission` is given to the test's own trusted setup, not sent. The profile digest is a fixed made-up value; the subprocess tests write a fresh profile and use its real digest.
