# Schemas

The formats NUVO reads and writes. The program is built with these four files and checks against them.

| File | Describes |
|---|---|
| `events.v1.json` | the journal of a run, one event per line |
| `rpc.v1.json` | the messages of `nuvo rpc` |
| `receipt.v1.json` | the sealed receipt at the end of a run |
| `run-state.v1.json` | the state of a run as `nuvo rpc` reports it, worked out from the journal; what lasts is the journal |

`rpc.v1.json` and `receipt.v1.json` take the form of a chosen model's name from `events.v1.json`, so use the four files together. Since 0.2.0 that name may contain a slash (`vendor/model`); a program with the older files refuses such a name.
