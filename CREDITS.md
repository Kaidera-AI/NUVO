# Credits

NUVO exists because a lot of people published their work. This file records
the work that shaped its design, as far as we know it, and it says different
things about the two kinds of source. The project sections give each licence at
the exact commit that licence was read at. The paper section gives identifiers
only: no licence has been checked there, and there is no commit to pin. Either
way a reader can check the claim and its source.

Two kinds of entry:

- **Reused**: code NUVO builds on. Each one appears in NOTICE with the
  attribution its licence requires before the release that first carries it.
- **Reference**: read, scored and learned from, not copied. A reference is a
  design debt acknowledged, not a dependency.

## Reused

| Project | URL | Licence at pin | Pin | Read on |
|---|---|---|---|---|
| Pi v1.10.0 | https://github.com/earendil-works/pi | MIT | 23b38e60d350 | 2026-12-22 |

The Responses implementation, the patterns for a context overflow and the shape
of the read, write, edit and bash tools in `nuvo-chat` are adapted from this release.

All other entries below are references.

NUVO reads the hook form and the skill folders of Claude Code, so that a guard
or a skill made for it can be used here. No code of it is in NUVO.

How to read the columns. **Pin** is the commit whose licence was read, shortened
to twelve characters; the full hash is shown once, at the foot of this file.
**Read on** is the date the licence was actually read: 26 November 2026 for the
research pass, 27 November 2026 where a licence file was re-read and its content
hashed, 22 December 2026 for Pi. A licence here is what the project states at
that pin. Where a repository declares no machine-readable licence, the row says
what was read instead of guessing; such a component is not adopted until its
licence file has been read and recorded. A row with no pin is a paper, cited by identifier.

## Harnesses and starting points

| Project | URL | Licence at pin | Pin | Read on |
|---|---|---|---|---|
| omp (Oh My Pi) | https://github.com/can1357/oh-my-pi | MIT | a269fb0cf49e | 2026-11-26 |
| DeepSeek Harness | https://github.com/deepseek-ai/deepseek-harness | MIT at the root, with exceptions stated in the project | 4b399c39a6d1 | 2026-11-26 |
| OpenCode | https://github.com/anomalyco/opencode | MIT | 586fa9038aeb | 2026-11-26 |
| Crush | https://github.com/charmbracelet/crush | FSL-1.1-MIT | f84f6c619da6 | 2026-11-26 |
| Gemini CLI | https://github.com/google-gemini/gemini-cli | Apache-2.0 | 60f8082b14ff | 2026-11-26 |
| Qwen Code | https://github.com/QwenLM/qwen-code | Apache-2.0 | 80b5b74569a2 | 2026-11-26 |
| OpenClaw | https://github.com/openclaw/openclaw | MIT | 25a69e014b77 | 2026-11-26 |
| Continue | https://github.com/continuedev/continue | Apache-2.0 | 5522c6f44ca0 | 2026-11-26 |
| Aider | https://github.com/Aider-AI/aider | Apache-2.0 | 5dc9490bb35f | 2026-11-26 |
| OpenKai | https://github.com/Kaidera-AI/OpenKai | MIT | 08d70846e60d | 2026-11-26 |

## Rust bases, libraries and components

| Project | URL | Licence at pin | Pin | Read on |
|---|---|---|---|---|
| Codex (codex-rs) | https://github.com/openai/codex | Apache-2.0 | 61369c4e95c3 | 2026-11-26 |
| goose | https://github.com/aaif-goose/goose | Apache-2.0 | d1438fde28d6 | 2026-11-26 |
| ForgeCode | https://github.com/tailcallhq/forgecode | Apache-2.0 | a22b49288856 | 2026-11-26 |
| Orcacode harness | https://github.com/okikorg/orca-harness | Apache-2.0 | d89bf274c225 | 2026-11-26 |
| basis | https://github.com/oops-rs/basis | MIT | f6502d6f1620 | 2026-11-26 |
| jcode | https://github.com/1jehuang/jcode | MIT | 82945fe53c82 | 2026-11-26 |
| rs-code-assistant | https://github.com/eejd/rs-code-assistant | MIT | 1aa5f74d2fbb | 2026-11-26 |
| Zed | https://github.com/zed-industries/zed | GPL-3.0-or-later for the agent crate, read from `crates/agent/Cargo.toml` and `LICENSE-GPL` at the pin; the repository root declares no single licence | bbde02be430d | 2026-11-27 |
| Agent Client Protocol, Rust SDK | https://github.com/agentclientprotocol/rust-sdk | Apache-2.0 | 4656755a625c | 2026-11-26 |
| rig | https://github.com/0xPlaygrounds/rig | MIT | f4d73dacdfab | 2026-11-26 |
| genai | https://github.com/jeremychone/rust-genai | Apache-2.0 | 2a8a5b39c960 | 2026-11-26 |
| async-openai | https://github.com/64bit/async-openai | MIT | 18a85cba921c | 2026-11-26 |
| Model Context Protocol, Rust SDK | https://github.com/modelcontextprotocol/rust-sdk | Apache-2.0 as declared by the workspace manifest at the pin; `LICENSE` records legacy MIT contributions and separately licensed documentation | e81f92432dd8 | 2026-11-27 |
| ratatui | https://github.com/ratatui/ratatui | MIT | 87417f360e49 | 2026-11-26 |
| rust-landlock | https://github.com/landlock-lsm/rust-landlock | MIT OR Apache-2.0, from `LICENSE-MIT` and `LICENSE-APACHE` at the pin | a05c41757855 | 2026-11-27 |
| bubblewrap | https://github.com/containers/bubblewrap | LGPL, from `COPYING` at the pin; NUVO starts the installed program and carries no code of it | 10041dc38b56 | 2026-11-27 |
| Atuin | https://github.com/atuinsh/atuin | MIT | 21cf3b8ea96a | 2026-11-26 |
| NVIDIA Switchyard | https://github.com/NVIDIA-NeMo/Switchyard | Apache-2.0 | 435d3b9ac928 | 2026-11-26 |
| aichat | https://github.com/sigoden/aichat | MIT OR Apache-2.0, from `LICENSE-MIT` and `LICENSE-APACHE` at the pin | 82976d349ad9 | 2026-11-27 |

## Routing, accounts and operations

| Project | URL | Licence at pin | Pin | Read on |
|---|---|---|---|---|
| LiteLLM | https://github.com/BerriAI/litellm | MIT outside its enterprise terms | 52f22bbc17f5 | 2026-11-26 |
| RouteLLM | https://github.com/lm-sys/RouteLLM | Apache-2.0 | 0b64fdafe049 | 2026-11-26 |
| Claude Code Router | https://github.com/musistudio/claude-code-router | MIT | 6b6ca0cbc473 | 2026-11-26 |
| CC Switch | https://github.com/farion1231/cc-switch | MIT | d07f86ef32ff | 2026-11-26 |
| Ponytail | https://github.com/DietrichGebert/ponytail | MIT | ebd8654c2c62 | 2026-11-26 |

## Papers

Read as design references. Each paper is under its own licence on its own
preprint page; that licence has not been checked, and nothing is redistributed.
There is no commit to pin: the identifier is the version.

| Paper | Identifier | Read on |
|---|---|---|
| Rethinking Routing with Prefill Activations | arXiv:2603.20895 | 2026-11-26 |
| RouteLLM: Learning to Route LLMs with Preference Data | arXiv:2406.18665 | 2026-11-26 |
| BaRP: Bandit Routing | arXiv:2510.07429 | 2026-11-26 |
| Avengers-Pro: ensemble routing across models | arXiv:2508.12631 | 2026-11-26 |
| Mixture-of-Agents | arXiv:2406.04692 | 2026-11-26 |
| Self-MoA | arXiv:2502.00674 | 2026-11-26 |
| LLM-Blender | arXiv:2306.02561 | 2026-11-26 |

## Full pins

    Pi v1.10.0                  23b38e60d3506a7fefc2b31db65e680f4d7a8350
    omp                         a269fb0cf49e752224d29fd1fc69c4a39f74e6d3
    DeepSeek Harness            4b399c39a6d1479cd84ca591b4d7c88e24d38a96
    OpenCode                    586fa9038aeb4bf442b3b16a55e8ece8248700fc
    Crush                       f84f6c619da6e346e72e095ed00cd79a50bb2d65
    Gemini CLI                  60f8082b14ffa7f10b608270232f3f57b5abbec8
    Qwen Code                   80b5b74569a21752d71ee693bd45d40683773cfd
    OpenClaw                    25a69e014b772d5062cf74573085ca338e849158
    Continue                    5522c6f44ca0ac3528b37244818fbfa39b5af470
    Aider                       5dc9490bb35f9729ef2c95d00a19ccd30c26339c
    OpenKai                     08d70846e60d39c7815c76ef532e6c135f0a22bd
    Codex                       61369c4e95c37ebd3a8cbe8437e3c060d132bc5d
    goose                       d1438fde28d6669e0f34cbd2ae90c5fbe903f8d1
    ForgeCode                   a22b49288856d5b3f3ca57e8532683d54a662c8c
    Orcacode harness            d89bf274c225075ae3f3b1f305a4717e05990ab7
    basis                       f6502d6f162029d9483d6bcb1701b3877c16ec55
    jcode                       82945fe53c820756cbf29935ff935b50df6afce8
    rs-code-assistant           1aa5f74d2fbb8e09f94ffac1a6e519f3dcbbef5b
    Zed                         bbde02be430d018f2c590671d22f89304be03d8b
    ACP Rust SDK                4656755a625c6747ecde84b3358a0a9e8af9f9b0
    rig                         f4d73dacdfabb3d9daa3f1de091efa490a84c601
    genai                       2a8a5b39c96028d2143d8754ee2bba42a79e32c5
    async-openai                18a85cba921ccef08b2d058e5080f7083071e39c
    MCP Rust SDK                e81f92432dd8411ee5f021707e998c4a08e68b12
    ratatui                     87417f360e497cad3fe517a6013675ca81d9c295
    rust-landlock               a05c417578557827ddedabe130615bef1e9de376
    bubblewrap                  10041dc38b56305317862a0f69d61f8f2113f774
    Atuin                       21cf3b8ea96aff478baab9a3f211b9859878c15d
    Switchyard                  435d3b9ac928db77f88c36e85c170ed6b15856a6
    aichat                      82976d349ad97ac9aae0655ad631dace5e2a6385
    LiteLLM                     52f22bbc17f53a84736fc19b4d63852988f55d3f
    RouteLLM                    0b64fdafe049e596a3f5657c219329f24af24198
    Claude Code Router          6b6ca0cbc47398fb95d55cf01cc5734d45da1130
    CC Switch                   d07f86ef32ffe3cf739efad4e99570f59f9cc4c0
    Ponytail                    ebd8654c2c627f721eb8f9c0d1bd4090a29f9e10

## What this file does not claim

A licence line here is what the project states at the pin, not legal advice, and
not a survey of every transitive dependency. When a component enters the build,
its exact terms are read again at the version being built, its attribution is
copied into NOTICE (code taken over) or into THIRD-PARTY-LICENSES.txt (a
library), and the dependency policy refuses anything it does not admit. Where a row says the licence file was read, that file's content was
hashed when it was read.

Corrections are welcome: if a licence, a pin or a URL here is wrong, say so and
it is fixed in the next commit.
