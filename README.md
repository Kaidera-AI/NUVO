# NUVO

A small AI coding harness, written in Rust by Kaidera.

NUVO connects a model to your project: it reads files, and asks before it changes one or runs a command that does more than look. You bring the model: an address and a key of your own.

**Status: 0.2.2, early.** There are packages for Linux on x86-64 and for Macs with Apple silicon. On a Mac NUVO has chats, but not yet runs from an order file.

## Get it

Both packages are on the [releases page](https://github.com/Kaidera-AI/NUVO/releases/tag/v0.2.2), with the file `SHA256SUMS` to check them. These lines download one, check it, unpack it and start it:

**Linux on x86-64**, with glibc 2.39 or newer, as in Rocky and RHEL 10, Ubuntu 24.04 or Debian 13:

```sh
curl -fLO https://github.com/Kaidera-AI/NUVO/releases/download/v0.2.2/nuvo-0.2.2-x86_64-linux.tar.gz
curl -fLO https://github.com/Kaidera-AI/NUVO/releases/download/v0.2.2/SHA256SUMS
grep x86_64-linux SHA256SUMS | sha256sum -c
tar -xzf nuvo-0.2.2-x86_64-linux.tar.gz
./nuvo-0.2.2/nuvo --version
```

**Mac with Apple silicon**, macOS 13 or newer (tested on macOS 27):

```sh
curl -fLO https://github.com/Kaidera-AI/NUVO/releases/download/v0.2.2/nuvo-0.2.2-macos-arm64.tar.gz
curl -fLO https://github.com/Kaidera-AI/NUVO/releases/download/v0.2.2/SHA256SUMS
grep macos-arm64 SHA256SUMS | shasum -a 256 -c
tar -xzf nuvo-0.2.2-macos-arm64.tar.gz
./nuvo-0.2.2/nuvo --version
```

The program for the Mac is signed by Kaidera and checked by Apple. At its first start the Mac asks Apple about it, so be online then.

The check must say `OK`. Then put `nuvo` into a folder of your `PATH`, or give its full path to your app. Everywhere else, [build it](#build-it). Kaidera's KOS brings NUVO with it; there is nothing to install.

## Two ways to use it

These are the two for people. `nuvo --help` also names the calls that a program such as Kaidera's KOS makes.

**In an editor or app.** `nuvo acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com) over standard input and output. The app shows the chat; NUVO does the work.

**Alone, from an order file.** `nuvo run` does one task and ends by itself:

```sh
cd my-project
nuvo run --order order.txt --result result.txt --minutes 10
```

It prints one JSON object per line and writes the model's last answer to `result.txt`; if there was no answer, the file says how the run ended. Inside the project the result file must be a plain file: no link leads to it, its path does not go back with `..`, and it has no second name (a hard link). A link of your own from outside the project is followed. If nothing was started, there may be no file.

Its commands run in a closed box: the project can be read and changed, except the git data that is in it at the start (every `.git` with the data it names, and repositories without a working copy) and folders NUVO could not look into; there is no network and none of NUVO's own keys in the box. What a run writes can still start programs later, outside the box: a script, or a new project with git settings of its own. So look at it first. This needs Linux and the program `bwrap` (package `bubblewrap`); on a Mac NUVO says so and starts nothing. Without a working box the run does not start, and neither does it where a `.git` cannot be protected: when it is a link, or when the folder itself is the data of a working copy inside it.

`--read PATH` lets the run read one more place. `--env NAME` hands one variable of your environment on to its commands. It is meant for settings: a name that looks like a key, a token or a password is refused, but NUVO cannot know every secret by its value, so do not hand one on under another name.

| Exit code of `nuvo run --order` | Meaning |
|---|---|
| 0 | finished, or ended with a question; the last line says which |
| 1 | failed, for example refused, cut short or paused by the provider |
| 3 | nothing was started |
| 4 | the time limit was reached |
| 5 | stopped from outside |

"Finished" means the model says it is done. Look at the change before you use it.

## Choose the model

| Variable | Value |
|---|---|
| `NUVO_PROVIDER_URL` | the address, for example `https://api.openai.com/v1` |
| `NUVO_PROVIDER_KEY` | your key |
| `NUVO_PROVIDER_FORMAT` | `chat_completions` (default), `responses` or `messages` |
| `NUVO_MODEL` | the model's name at that provider |
| `NUVO_EFFORT` | optional, for example `low`, `medium`, `high` |
| `NUVO_CONTEXT_WINDOW` | optional, the model's context size in tokens |

An app can also hand over accounts and models itself, without these variables. NUVO writes no key to a file and gives none to the commands it runs. An address outside your own network must use HTTPS.

## What it asks, and what not

In a chat:

- Reading a file needs no question, also outside the project.
- Changing a file inside the project asks, once or for the whole chat, as you choose. The app shows each change. Use version control.
- Commands that only look, such as `ls` or `git status`, need no question. They run in a shell of their own that starts clean, without what earlier commands or the project set up, and git starts no hook. NUVO asks all the same when the name leads to a program of the project, or when git could start one: because a setting of the project names it, or because there is another project inside (a submodule). If your whole home folder is the project, the programs in it count as programs of the project. Programs that your own settings of git name, such as `git-lfs`, start as they always do, unless the setting could lead into the project.
- Other commands ask, once or for the whole chat, as you choose. When a chat is opened again, NUVO asks anew.
- These ask every time: deleting, publishing, sign-ins and the like; changing a file outside the project, in a `.git` folder, or one that has a second name (a hard link); opening or changing a file whose name says that it holds secrets, such as `.env` or a private key.
- A command you allow runs with your own rights and sees the environment NUVO was started with, except NUVO's own variables. There is no closed box around a chat.

In a run from an order file nobody can answer. The closed box is the limit there, and NUVO refuses what it would otherwise ask every time.

## A guard of your own

The owner of a computer can have every tool call checked by a program of their own. Create `/etc/nuvo/guard.toml`:

```toml
program = "/absolute/path/to/guard"
timeout_seconds = 10 # optional: 1 to 60, 10 if left out
```

The file, the program and every folder above them must belong to root, and only root may write to them; a folder like `/tmp`, where everybody may only change their own files, is accepted above them. NUVO checks this. The guard starts with a small environment: `HOME`, `USER`, `LOGNAME`, `LANG`, `LC_*`, `TZ`, `TMPDIR`, `XDG_RUNTIME_DIR`, `XDG_CONFIG_HOME`, and a `PATH` with only the system's folders (`/usr/local/bin`, `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`). Call other programs, such as those of Homebrew, by their full path. NUVO ends it with everything it started; what it moves to the background as a service of its own, it has to end itself.

**Before each tool call** the guard gets a JSON object on standard input:

```json
{"hook_event_name":"PreToolUse","session_id":"...","cwd":"/project","tool_name":"bash","tool_input":{"command":"ls"},"harness":"nuvo"}
```

The form is that of a `PreToolUse` hook of Claude Code, but the tools are NUVO's own:

| `tool_name` | `tool_input` |
|---|---|
| `read` | `path`, `offset`, `limit` |
| `write` | `path`, `content` |
| `edit` | `path`, `edits`: a list of `oldText` and `newText` |
| `bash` | `command`, `timeout` in seconds |
| `recall`, `remember`, `emx` | `query` or `id`, `text`, `question`: only with Cortex or a rules file |

The shell of a chat stays open, so a command can name a file by a variable that an earlier one set. For such a `bash` call the object also has `variables`, for example `{"F":".env"}`: each name after `$` or `${` in the command that is set before it runs, with its value. Such a value can be a secret, so do not write it down.

`cwd` is the folder in which the action runs; `CLAUDE_PROJECT_DIR` in its environment is the project folder. It answers with:

- exit code 0 and nothing printed: no opinion.
- exit code 0 and `hookSpecificOutput` with `hookEventName` `PreToolUse`, a `permissionDecision` of `allow`, `ask` or `deny`, and if you like a `permissionDecisionReason`. After `allow`, NUVO still asks what it would have asked. In a run from an order file `ask` counts as no.
- exit code 2: no, with the reason on standard error.

If the settings are wrong, the guard fails, or it ends without a word before NUVO could hand it the whole request, the tool call is held. The guard sees the text of a command, not what a script makes of it.

**At the start of a chat or an order**, when a saved chat is opened again and after a chat was shortened, NUVO asks the guard for the rules that hold here. It calls it with the two words `nuvo Start` and this object:

```json
{"hook_event_name":"SessionStart","source":"startup","session_id":"...","cwd":"/project"}
```

`source` is `startup`, `resume` or `compact`. The guard prints the rules as plain text, or as `additionalContext` in `hookSpecificOutput`, or nothing. NUVO tells them to the model. If the guard fails here, the chat starts all the same and one line says so. Rules that leave the model no room to work are refused with a message; choose a model with a larger context then.

The file `AGENTS.md` of the project is told to the model too, as notes of the project: up to 32 KB, and only a plain file of the project. It cannot replace the rules of the guard. Both are words to a model, which can still be misled; what must never happen belongs into the check before each tool call.

Without the file, NUVO works without a guard.

## Long chats

With a known context size, NUVO shortens a chat before it is full: at 180,000 tokens, or earlier with a smaller model, so that 16,384 tokens (or a quarter of the context, if that is less) stay free. Without a known size it shortens once, when the provider says that the chat is too long. What you said and has no finished answer yet stays word for word beside the summary; only when it would take more than a quarter of the room its middle is left out. The full history of a chat stays on disk in `~/.local/share/nuvo`; a run from an order file keeps none.

## With Kaidera

If the program `cortex` is installed, `boot <worker>` as the first line of a message signs the chat in to Kaidera's Cortex, unless the app has already chosen who works there. NUVO can then recall and save notes of the project and look up the rules of your team. NUVO works without it.

The NUVO inside Kaidera's KOS is updated by KOS. `nuvo update` hands over to KOS on this computer. If it finds none, it only says that NUVO is updated by KOS, changes nothing and ends with exit code 1.

## Build it

With [Rust](https://rustup.rs); `rust-toolchain.toml` names the version:

```sh
cargo build --release --locked -p nuvo-cli
./target/release/nuvo --version
cargo test --workspace --locked
```

On Linux the tests also need `git` and `bubblewrap`. In a container the tests of the closed box fail, unless it may make namespaces of its own.

If you hand the program on, put the licences of everything built into it beside it. From the repository, run `cargo run --offline --locked -p nuvo-notices -- x86_64-unknown-linux-gnu THIRD-PARTY-LICENSES.txt` (on a Mac, use `aarch64-apple-darwin`).

## Security

Please report a weakness privately, with "Report a vulnerability" under the Security tab of this repository, not in a public issue.

## Licence

Apache License 2.0, in [LICENSE](LICENSE). [NOTICE](NOTICE) names the code adapted from others, [CREDITS.md](CREDITS.md) the work NUVO learned from.
