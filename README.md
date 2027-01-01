<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="brand/nuvo-dark.svg">
    <img src="brand/nuvo-light.svg" alt="NUVO" width="320">
  </picture>
</h1>

NUVO lets an AI model work on your code. It is a small program, written in Rust by Kaidera. Programs of this kind are often called a coding agent or a harness.

In a chat it reads your project, and asks before it changes a file or runs a command that does more than look. In a run from an order file it asks nobody and works in a closed box instead. You bring the model: an address and a key of your own.

What NUVO reads, and what its commands print, goes to the model provider you choose. A request also carries the name and version of NUVO. NUVO itself sends nothing to Kaidera.

**Status: 0.2.29, early.** There are packages for Linux on x86-64 and for Macs with Apple silicon.

## Get it

Both packages are on the [releases page](https://github.com/Kaidera-AI/NUVO/releases/tag/v0.2.29). These lines download one, check that it is complete and unchanged, unpack it and start it. The check must say `OK`; stop if it does not.

**Linux on x86-64**, with glibc 2.39 or newer, as in Rocky and RHEL 10, Ubuntu 24.04 or Debian 13. Rocky and RHEL 9 are too old for this package.

```sh
curl -fLO https://github.com/Kaidera-AI/NUVO/releases/download/v0.2.29/nuvo-0.2.29-x86_64-linux.tar.gz
curl -fLO https://github.com/Kaidera-AI/NUVO/releases/download/v0.2.29/SHA256SUMS
grep x86_64-linux SHA256SUMS | sha256sum -c
tar -xzf nuvo-0.2.29-x86_64-linux.tar.gz
./nuvo-0.2.29/nuvo --version
```

**Mac with Apple silicon**, macOS 13 or newer (tested on macOS 27):

```sh
curl -fLO https://github.com/Kaidera-AI/NUVO/releases/download/v0.2.29/nuvo-0.2.29-macos-arm64.tar.gz
curl -fLO https://github.com/Kaidera-AI/NUVO/releases/download/v0.2.29/SHA256SUMS
grep macos-arm64 SHA256SUMS | shasum -a 256 -c
tar -xzf nuvo-0.2.29-macos-arm64.tar.gz
./nuvo-0.2.29/nuvo --version
```

The program for the Mac is signed and was checked by Apple. At its first start the Mac asks Apple about it, so be online then. If nothing happens after a command, look for a question of the Mac about access to a folder, perhaps behind the window, and allow it.

Then put `nuvo` into a folder of your own that is in your `PATH`:

```sh
mkdir -p ~/.local/bin
mv nuvo-0.2.29/nuvo ~/.local/bin/
nuvo --version
```

If the last line says "command not found", as on most Macs, add the folder to your `PATH` and open a new terminal: `echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc` (`~/.bashrc` on most Linux systems). For other systems, [build it](#build-it). KOS, Kaidera's desktop app, brings NUVO with it. `nuvo --help` names the commands, and each one explains itself, for example `nuvo update --help`.

To check by hand that the list `SHA256SUMS` comes from Kaidera, load `SHA256SUMS.sig` from the same place and ask `ssh-keygen`, which is on every Mac and most Linux systems. It must say `Good "nuvo-release" signature`:

```sh
curl -fLO https://github.com/Kaidera-AI/NUVO/releases/download/v0.2.29/SHA256SUMS.sig
echo 'kaidera ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIN6TRQO6i5EFxyUDUNq7Fhq2KAcp7ihs+wmOEZTzdaa/' > kaidera.key
ssh-keygen -Y verify -f kaidera.key -I kaidera -n nuvo-release -s SHA256SUMS.sig < SHA256SUMS
```

**Later versions.** `nuvo update` installs the newest release from GitHub after it has checked this signature by itself. The versions lie together in one place of their own: `~/.local/share/nuvo` on Linux, `~/Library/Application Support/nuvo` on a Mac, or `NUVO_HOME`. Each version is a folder with the program, the package it came from under the name that `SHA256SUMS` gives it, `SHA256SUMS`, `SHA256SUMS.sig` and the lease that KOS reads; only you can open that place. The command `~/.local/bin/nuvo` is a link to the version in use, and switching is one rename of a new link. A program already at that name which NUVO did not put there is left as it is, unless it is the NUVO that runs: then the link takes its place. A NUVO that is that program itself, and not a link, looks for a new version once a day at a start like one in the place, and installs only a newer one. `nuvo update` with the version it already runs installs that version into the place and leads the command to it. `nuvo update --check` only looks. `nuvo update --file <package.tar.gz>` installs a package you downloaded, with `SHA256SUMS` and `SHA256SUMS.sig` beside it, and needs no network; it never goes back to an older version than the one the command leads to, and a version that no longer passes its signed list does not hold it back. `nuvo update --back` returns to the version before the last update, and only one whose signed list still holds; a second `--back` goes forward again. NUVO remembers the version you left: the daily look does not put it back by itself, only a newer version does, or `nuvo update` when you ask. The first update that 0.2.29 or later makes over a NUVO you put there by hand keeps that program, and `--back` leads to it again. An update made by 0.2.27 leaves the old program beside the command as `nuvo.before`, which `--back` does not use. Two updates at once: the second says busy. If anything breaks, the version in use stays. With `--json` the answer is JSON. If KOS installed NUVO, `nuvo update` hands the request to KOS. NUVO 0.2.2 and older do not know this command: download the latest release by hand once.

**Each start checks itself.** At every start of a chat or a run, a NUVO that runs from this place checks that its version still passes its own signed list: the signature, the row of this system and the version, and the sum of the package that this row gives. It then compares the program with the program inside that package, byte for byte. With a program of about 30 MB the check takes about 0.2 s at a start on an ordinary machine. A program that was replaced does not check itself: whoever replaces it can replace the package, the list and its signature with it. The wall is the check by KOS from outside, which reads the same folder and the same signed list. If the check does not pass, the version before that passes starts instead with the same arguments, and one sentence on standard error says so. If no version passes, one sentence says how to install NUVO again, and NUVO goes on with the program that runs.

**A new version, once a day.** At most once a day, at a start, and in the background without delaying it, NUVO looks for a new version. The day counts as looked only when the look is done, not when it starts; a look that started and did not finish is not started again for an hour. `nuvo update --by-itself` is the default: it installs the new version, and the next start says which version runs and that it is new. `nuvo update --ask` only says at the next start that a new version is there, and how to get it. The choice lies in this place; no file of a project and no variable changes it. The look asks GitHub for the signed list and nothing else: nothing about you or your project is sent. An open chat keeps its version. Without a network the look fails quietly, and the start goes on.

## Choose the model

| Variable | Value |
|---|---|
| `NUVO_PROVIDER_URL` | the address, for example `https://api.openai.com/v1` |
| `NUVO_PROVIDER_KEY` | your key; leave it out for a server that needs none |
| `NUVO_PROVIDER_FORMAT` | `chat_completions` (default), `responses` or `messages` |
| `NUVO_MODEL` | the model's name at that provider |
| `NUVO_EFFORT` | optional, for example `low`, `medium`, `high` |
| `NUVO_CONTEXT_WINDOW` | optional, the model's context size in tokens |
| `NUVO_TOKENS_PER_MINUTE` | optional, how many tokens the provider takes from you in a minute for this model |
| `NUVO_MODELS` | optional, more models at the same address, see [A second model](#a-second-model) |
| `NUVO_PARTNER` | optional, one of these models as a partner, see [Two models on one message](#two-models-on-one-message) |
| `NUVO_FUSION` | with a partner: `check` (default), or `full` with a common look and a talk before the work |
| `NUVO_HOME` | optional, where NUVO keeps its chats and its versions instead of `~/.local/share/nuvo` |

| Provider | `NUVO_PROVIDER_URL` | `NUVO_PROVIDER_FORMAT` |
|---|---|---|
| Anthropic | `https://api.anthropic.com/v1` | `messages` |
| Google Cloud | leave it out | `chat_completions`, or `messages` for Claude |
| OpenAI | `https://api.openai.com/v1` | `responses` or `chat_completions` |
| a server on your own computer | for example `http://localhost:11434/v1` | `chat_completions` |

**Google Cloud** has no simple key for these models. Make a service account with the role Agent Platform User and a key of the type JSON for it, and give NUVO the whole file as the key: `NUVO_PROVIDER_KEY="$(cat file.json)"`. NUVO signs in to Google with it and gets a new token each hour; file and token stay in memory. The models are those of your project at the place `global`; for another place set the address, for example `https://aiplatform.eu.rep.googleapis.com/v1/projects/PROJECT/locations/eu`. Names look like `google/gemini-3.8-flash`, those of Claude like `claude-sonnet-5-6`. This way was tested against a server that plays Google, not yet with a real account.

NUVO adds `/chat/completions`, `/responses` or `/messages` to the address by itself. An address outside your own network must use HTTPS. An app can also hand over accounts and models itself, without these variables.

### Your ChatGPT plan instead of a key

```sh
nuvo plan sign-in chatgpt
NUVO_PLAN=chatgpt NUVO_MODEL=gpt-6.2-sol nuvo acp
```

NUVO uses OpenAI's own way for this, [Sign in with ChatGPT](https://developers.openai.com/siwc). Your browser opens OpenAI's page, you allow NUVO to use your plan, and the command shows the models of the plan. NUVO never sees your password. With `NUVO_PLAN`, leave out `NUVO_PROVIDER_URL` and `NUVO_PROVIDER_KEY`.

- **Your browser runs on another computer?** Its last page, which begins with `http://127.0.0.1`, cannot be shown there. Copy its address and paste it into the waiting command. The code in it works once and only for this sign-in.
- **What it costs.** What NUVO asks a model counts toward your plan and its limits. See it, and set a limit for NUVO, in [ChatGPT's settings](https://chatgpt.com/settings/usage). When the limit is reached, NUVO stops and says so; it never goes over to a key by itself.
- **Where the sign-in lies.** In `~/.local/share/nuvo/credentials-chatgpt.json`, or under `XDG_DATA_HOME`, readable only by you. NUVO renews it about once an hour. Do not copy the file to use it twice: each renewal works once, so the copies would end each other's sign-in.
- `nuvo plan status chatgpt` says who is signed in, `nuvo plan models chatgpt` lists the models, and `nuvo plan sign-out chatgpt` ends it here and at OpenAI. `sign-in … --new` puts another account in its place, and open chats go on with that one. If the new account does not let NUVO use its plan, the one from before stays.
- The commands of a run in its closed box cannot open the file; a run whose project contains it does not start. In a chat NUVO asks you before a model may read it.

OpenAI opens this way to open-source tools that run on your own computer. This part was tested against a server that plays OpenAI, not yet with a real account.

Choose **Auto** in the app or with `/model` when your account offers at least two models with prices in the same currency and known strengths. NUVO asks the account's cheapest model to classify the first message and counts that call toward your usage. It names the cheapest model strong enough for the work, or the strongest available if none qualifies. With a picture, a failed classification, or a wait longer than 15 seconds, NUVO assumes normal work. It keeps the model when you reopen the chat. If that model goes away, NUVO chooses again from the same account using the same classification. For reviews and orders, choose a specific model.

A model at a private IP address, localhost, or an HTTP name on your private network may take up to 30 minutes to begin its answer; Stop and an order's time limit still work. Set the model's context size so NUVO can shorten the starting instructions for a small window. From Ollama at an `http` address, and only from Ollama, NUVO asks once in each chat how much the model reads before it sends your first message. Ollama loads the model for that; if it takes more than 45 seconds, the chat says so.


The app's `maxOutput` limits an answer with `messages`. With `chat_completions` NUVO sends it only over plain HTTP, as `max_tokens`; with `responses` it does not send it.

On an HTTP server on your own network, a model may write a tool call as JSON in its answer. If the whole answer consists of calls to tools NUVO offered, NUVO handles them like any other tool call, with the same approval and guard checks. Ask the model to put an example call alongside an explanation if you want to see it as text.

NUVO does not write the provider key to a file and does not give it to the commands it runs. A key that you type into a chat, or that a command prints, is saved with the chat.

## Two models on one message

In an app that offers it, choose a leading model and a different model as its partner. The leading model does the task, then the partner checks it. Short messages skip the joint look and talk. Only one model writes to the project at a time.

If files changed, the partner checks the work and writes and runs its own tests in a copy that is thrown away where the computer allows it. Otherwise it checks in the project and NUVO takes the check's files away again. The leading model can repair the work twice. If the check still fails, the leading model hands over or its provider fails, the partner takes over from the files as they were before the message. Tests run on both results and the better result stays; if tests cannot tell, the leading model checks the partner's result. When exchanging results, NUVO never touches files that Git does not know or files you changed meanwhile. It sees such a change only between two calls of a tool: an ordinary file that you change while a tool runs counts as changed by NUVO, so do not work on the same files then. Without Git, takeover is not available. If one of the two models breaks off, the other one goes on, and the chat says which one it was, why, and that nobody checked the work. A safety stop is different: if a provider's filter stops either model, or either model refuses, the message [ends there](#when-a-provider-stops-an-answer).

The first line of a completed check says whether it accepts the work or asks for a repair. If Stop or a fault leaves changes without a verdict, NUVO saves them with the chat. The partner checks them on the next message it can check, even if you reopen the chat or ask a question. If that message changed nothing itself, you read what the partner found below your answer, and NUVO repairs it only when you ask. A verdict, refusal, safety stop or exchange clears the saved changes.

A message takes about twice as long and costs usage of both models. It gives you a second pair of eyes on the work, not a promise of a better result. In an order, or in an editor that offers no partner, set `NUVO_PARTNER` to a model in `NUVO_MODELS`. With `NUVO_FUSION=full` both models first look at the project without changing anything and talk about a plan, and the partner can help when the leading model is stuck. That takes longer and costs more.

## A council

Start a council from an app that offers it and choose four or more models from at least two makers, each with a context size of at least 80,000 tokens. Where the app lists no size, NUVO counts with 80,000; only a model on an `http` address of your own has to name it. Your question may have 20,000 bytes, the text files of the project that you add 60,000 bytes together. The members do not know who the others are and use no tools. They discuss the question, with numbered objections, and produce one document. There are at most four rounds, unless you ask for two more. You decide what to do about objections still open. If you stop it, the budget runs out or fewer than three members are left, you get the document as far as it is. If a provider's filter stops a member, or a member refuses, the council ends there: nobody is asked any more, and the document says at its top which member was stopped, in which part and with which words, and that there is no result. What to do next is your decision. Every member is asked several times, and each request costs usage of its model. NUVO writes nothing into your project; it keeps the record with your chats.

## Three ways to use it

**In an editor or app.** `nuvo acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com) over standard input and output. You do not start it by hand: in the settings of an editor that knows this protocol, add an agent with the full path of `nuvo` as command, `acp` as argument, and the variables from above. An app that you open from the Dock of a Mac does not see variables you set in a terminal. The app shows the chat; NUVO does the work. In a chat, `/model` shows the model, and `/model NAME EFFORT` changes it.

For the editor [Zed](https://zed.dev), for example, this goes into its `settings.json`. NUVO then stands in the agent panel under the plus sign. We tried it with Zed 1.33 on Linux.

```json
"agent_servers": {
  "NUVO": {
    "type": "custom",
    "command": "/full/path/to/nuvo",
    "args": ["acp"],
    "env": {
      "NUVO_PROVIDER_URL": "http://localhost:11434/v1",
      "NUVO_MODEL": "the name of your model"
    }
  }
}
```

A key does not belong in that file, because anyone who can read the file can read the key. Start the editor from a terminal in which `NUVO_PROVIDER_KEY` is set instead: `zed .`

NUVO uses the MCP servers your app supplies when opening a chat: programs on this computer, and servers at an address (streamable HTTP; without `https` only in your private network). It names those it skips, such as servers of the older SSE form. Before NUVO first starts or reaches a server in a chat, it asks and shows the server name and the command line or address with secrets removed. That permission covers restarts in the same chat. A program runs with the supplied variables and a small environment and ends with the chat. To a server at an address NUVO sends the headers your app supplies; signing in is the app's work.

NUVO lists tools with short descriptions, or a short list with its schemas at once, and shows a schema without asking again unless the owner's guard asks. Each tool call asks for permission. You can allow it once or allow that tool on that server for the rest of the chat. The guard checks every list, schema and call request. NUVO marks replies as outside data, removes values that look like secrets, and leaves MCP out of orders.

Use `offset` to continue a tool list and `query` to find tools by name or description. A tool call can wait 10 minutes for a result or progress, up to one hour in all. When you stop a call or it runs out of time, NUVO asks the server to cancel it. The server stays open if it takes the cancellation within a second. When startup fails, NUVO shows the end of the server's error output with sensitive settings removed.

Type `/review` to ask another configured model (the strongest other one of the same account, if NUVO knows how strong they are) to review what changed in the project folder since your first message. Type `/review NAME` to pick the reviewer. The heading reads “Changes since this chat began.” The review includes changes still in the files from commits made during the chat. When the files are as they were at your first message, the review uses the last commit so you can open a chat and review work done elsewhere.

To know what changed, NUVO remembers the commit at your first message. When files were already changed by then, it also keeps those files as they were, in the chat's private storage: up to 2,000 files and 64 MiB, and never files that can hold secrets, such as `.env`, or files that Git ignores. NUVO removes them when the chat has not been used for 30 days. If this takes longer than two seconds or is over the limit, or if the chat began with an older NUVO, the review starts from the commit instead, and its heading says that it also shows changes from before the chat.

The reviewer sees the project's `AGENTS.md` as it was when the chat was opened, your recent messages and whole-file diffs, and can look around the project with simple commands in a read-only sandbox. The chat lists files that did not fit. If no file fits, NUVO skips the review. Findings appear under the reviewer's model name, and NUVO waits for you to ask before making repairs.

<a id="private-files-and-other-models"></a>**Private files and other models.** Besides the model you chat with, the reviewer, a partner and the members of a council can get parts of your project, often at another provider. None of them gets a file that usually holds secrets, such as `.env`, also not under an ordinary name. A name that ends in `.env`, such as `prod.env`, counts too; example, sample and template files do not. NUVO looks at the whole project before it answers each message, and again before it gives another model a change or a copy of the project. It knows a private file again by its number on the disk, whatever is written into it later, and by its content, so also a copy, whatever its line ends are. When a private name is a link, NUVO also knows the link under another name and the place it leads to. For this it keeps fingerprints with the chat, made with a key of that chat, but no names and no content. A file of fewer than 9 bytes, such as one with only `{}`, does not count by its content, and one that is like a file with `example`, `sample` or `template` in its name when the chat begins counts as ordinary. A partner that works in your project asks you before it opens such a file; as long as one with an ordinary name is there, it asks before every command.

If NUVO cannot look, or needs more than 20 seconds, no other model gets anything of the project for this message, and the chat says so. When a private name is a link to a folder outside the project, or to a file there that NUVO cannot read, NUVO would not know a copy of what is there. Then no other model gets anything of the project in this chat, and an order that names another model does not start. Take the link out of the project and start a new chat or order. That is so for good in a chat that began with an older NUVO, because nobody knows what was renamed in it: start a new chat there. The model you chat with goes on in any case.

NUVO does not notice a copy that is changed before NUVO looks the next time, a private file that is saved anew with other content under an ordinary name between two looks, or a value from a private file that stands in another text, for example in a message, in the output of a command or in a source file. What Git already holds under another name is left out of the change too, but a model can still read the history of the project with Git. A council has no earlier look: it knows only the copies of files that are private at that moment.

Type `/compact` to make a chat shorter before it is full. For a long chat, NUVO can make several summaries in one turn, aiming to leave fewer than 40,000 tokens without cutting the last open question. Words after the command say what the summary must keep. The whole chat stays saved.

Type `/rename` followed by a name, or ask NUVO to rename the chat, to give it another title.

Paste PNG, JPEG, GIF or WebP pictures up to 5 MB into a chat, or ask NUVO to read a picture file in a chat or order. In the app, pictures from `read` and MCP tools appear in their tool results and stay in the chat history with pasted pictures. A request takes along the newest 20 of a chat at most. If the provider refuses a picture, NUVO tells you and goes on without it.

**For one text.** `nuvo answer` sends one message to the model and prints its answer, for example for a commit message. The model gets no tools and sees nothing of your project but what you send, and nothing is saved:

```sh
(echo 'Write a commit message for this change.'; git diff --staged) | nuvo answer
```

It uses the model and the variables from above. The exit code is 0 if the whole text arrived, 1 if not, and 2 if the command was not understood; the reason stands in the error output.

**Alone, from an order file.** `nuvo run` does one task and ends by itself. The order is plain text in your own words:

```sh
cd my-project
echo 'Correct the spelling mistakes in README.md.' > order.txt
nuvo run --order order.txt --result result.txt --minutes 10
```

NUVO writes the model's last answer to `result.txt`. If the worker answers before using a tool in the order, NUVO asks it once to do the work or repeat its complete answer, unless it asks a question for the lead. Two empty answers end the order as failed. A short follow-up after NUVO asks again, or after a check or repair, stands below the model's report, under the line `Later, after a check or a repair:`. If the run stopped before its end, the last line says why, for example `The order reached its time limit.` An answer that was not finished is left out; what arrived of it is among the events. Look at the change before you use it. `nuvo run --help` lists every option.

| Exit code of `nuvo run --order` | Meaning |
|---|---|
| 0 | finished, or without `--check` also ended with a question. The last line printed says which. |
| 1 | failed, for example refused, or cut short or paused by the provider |
| 2 | the command itself was not understood, for example `nuvo run order.txt` without `--order`: a line about it in the error output, and no `end` line |
| 3 | nothing was started: an empty order, a result file that another running order uses, a wrong option, no model, no working box, a missing variable |
| 4 | the time limit was reached |
| 5 | stopped from outside |
| 6 | with `--check`: ended with a question, or the check could not run or failed three times (`check_failed`). |
| 7 | with `--reviewer`: the second review still requested repairs (`review_failed`) |

Without `--check`, "finished" means the model says it is done.

## The closed box of a run

The commands of a run work in a closed box: the project can be read and changed, except the git data that is in it at the start (every `.git` with the data it names, the files that links in it lead to, such as a hook, and repositories without a working copy) and folders NUVO could not look into. These and the folders above them cannot be renamed or moved. In the box there is no network, no terminal, none of NUVO's own keys and no file that was open when NUVO started. On Linux the programs in it can reach each other on 127.0.0.1, so a test may start a server of its own; what runs outside, also on the same computer, stays out of reach. On a Mac no port can be opened. The home folder and the folder for temporary files are empty ones that belong to the box; the check and the reviewer get new ones.

On Linux this needs the program `bwrap`, version 0.10 or newer, or the 0.9.0 that Ubuntu 24.04 ships: `sudo dnf install bubblewrap` or `sudo apt install bubblewrap`. We try it on Rocky and RHEL 10, and in containers of Ubuntu 24.04 and Debian 13; Ubuntu 24.04 itself may hold `bwrap` back until the owner of the computer allows it. A Mac has everything that is needed (`sandbox-exec`); to build something there, install Apple's command line tools with `xcode-select --install`. Without a working box the run does not start, and neither does it where a `.git` cannot be protected: when it is a link, or when the folder itself is the data of a working copy inside it. Every program that NUVO starts gets only the open files meant for it. For this NUVO needs `close_range` (Linux 5.9 or newer) or a readable `/proc`, and on a Mac the list of its own open files. Where a system or a box around NUVO refuses that, NUVO starts no program.

On Linux `/tmp`, the home folder and the shared memory (`/dev/shm`) of an order lie in memory. Each holds at most a quarter of the memory that is free when the box starts, at least 256 MB and at most 8 GB. When one is full, a program gets "No space left on device", and the order goes on.

**Tools from your home folder.** The home folder in the box is empty, so tools that lie in yours are missing there until you add them. `--read PATH` lets the run read one more place, also under the name of a link that leads there. A place inside the project that you name with `--read` stays as it is, although the folder around it may be changed. A program folder of your `PATH` counts in the box if it may be read there. One that lies in the project does not count, because a command could change it: start such a program by its path, for example `.venv/bin/pytest`. In a linked working copy (`git worktree`) git works in the box only if you add `--read` with the `.git` folder of the original. Nothing can be downloaded, so fetch the packages your project needs before. With Rust from rustup, for example:

```sh
cargo fetch
rust=$(rustc --print sysroot)
export CARGO_HOME=~/.cargo
PATH="$rust/bin:$PATH" nuvo run --order order.txt --result result.txt --minutes 10 \
  --read "$rust" --read ~/.cargo/registry --env CARGO_HOME --check 'cargo test --offline'
```

On Linux a command can also write into a named pipe that lies in a place given with `--read`, so do not name a folder where a program listens on one. On a Mac a command can still write a line into the system's log and send a system notification that other programs may listen for.

A file of the project that has a second name outside it (a hard link) is one file with two names. A command that changes it changes it there too. Some package managers fill a project this way from a store in your home folder, so use copies where that matters.

In an order, `edit` and `write` replace only the project name of a regular file that has a hard link. Its other names keep the old text and permissions. NUVO refuses paths through links or mounts, files with access lists or extended attributes other than the system's SELinux label, and files whose permissions, owner or group it cannot keep.

`--env NAME` hands one variable of your environment on to the commands. It is meant for settings. NUVO refuses a name that looks like a key, a token or a password, and names that could change the box, such as `PATH`, `HOME`, `GIT_…` and `NUVO_…`. If a variable is not set, the run does not start. NUVO cannot know every secret by its value, so do not hand one on under another name.

`--read` and `--env` can be given more than once.

Give `--emx FILE` once to put up to three matching team rules before the order for the worker, planner and reviewer; keep the file outside the project and places given with `--read`. The shown rules go to the model's provider.

**What does not run.** NUVO goes by the words of a command. A command with one of these words does not run in an order, because nobody is there to say yes: `rm`, `sudo`, `chmod`, `chown`, `kill`, `curl`, `wget`, `ssh`, `scp`, `rsync`, `docker`, `podman`, `kubectl`, `terraform`, `aws`, `az`, `gcloud`, `gh`, `eval`, `publish`, `push`, `reset`, `clean`, `checkout`, `restore`, `rebase`, `--force` and some like them, and the [names of files that hold secrets](#what-it-asks-and-what-not) unless you give the file with `--may-read`. So `make clean` and `git checkout` do not run either. Only a command that just looks may hold them, such as `rg 'push|reset'`. The model hears which word it was and goes on without that step, or ends with a question for you. NUVO does not see what a script does inside, and it does not go by the words of a program that the model gives to Python or Node inside a command. A program that an order writes can change or delete files in the project folder, also files that Git does not know. So start an order in a copy of the project, or save your work first.

**Files with secrets.** Files and folders of the project that usually hold secrets, such as `.env` and `.ssh`, are hidden from every program an order starts, also from the check and from the models that plan and review. In ordinary work such a file does not reach the model, also when you edit, rename, link or replace it while an order runs. A file that has the same content as one of them, such as a copy, is hidden too: one that is there when the order begins from every program, and one that you make later before a reviewer or a partner gets to see the project. The place where a hidden file stood stays hidden until the order ends, also for an ordinary new file. A file with `example`, `sample` or `template` in its name that a private one is like when the order begins stays visible. This is no wall against a program that is written to get at your secrets: for that, run orders under an account of the system that cannot read them.

NUVO finds these files and folders by their names, and then other files by the same content. A link with such a name hides what it leads to in the project. NUVO looks before the order begins; if it cannot look or cannot hide something, the order does not start. During the order it looks before and after each command, and before another model gets to see the project, in every folder of the project. It leaves out `.git`, `node_modules` and `target`, and what goes beyond 10,000 folders, unless a folder there had a private file or one whose name begins with `.env` when the order began.
- **Your private files.** When you replace one or give it another name while a command runs, and the command could then read it, NUVO ends the command, shows none of its output and hides the file from the next command on, also under the new name. What the command changed in the project stays. A program may still read the file at that very moment and write it into a project file before NUVO ends it, and the model can read that project file later.
- **Private files of the order.** One that appears while a command or a background program of the order is running counts as made by the order, also when you made it. The order can read it, and NUVO says so once. What appears after the command has ended or reached its time limit does not count as the command's. When you stop a command, nothing that is new since NUVO last looked counts as made by it. When neither is running at the moment NUVO looks, a new private file is yours and hidden. So is one of the order that has changed or got another name since the last look, also under the new name, and NUVO says so once. NUVO cannot tell who changed it: the order loses its file then, even if a background program of its own wrote it and has ended. NUVO also checks for changes inside private folders the order made, without following links inside them. When no command or background program is running, NUVO hides the folder if it has more than 1,000 entries in all or if any part of the check fails. So make your own private files before the order begins or after it ends.
- **Before a command.** NUVO looks for private files directly before it hands a command, or the check, to the closed box. When there is a new one, NUVO hides it first, by a new box, and looks again. When new ones keep coming, NUVO does not run the command and says so.
- **Limits.** Between that last look and the start of the command lies a moment. What you make in it does not count as the command's and is hidden from the next one, but this command can read it, like a file that you make while it runs. On Linux, bash tells when a command has ended; what appears within one step of the clock of the disk after that, about a hundredth of a second, still counts as made by the order. On a Mac, NUVO learns it only after it has read the output; what appears until then counts as made by the order. When the disk has a clock of its own, such as a network drive, these borders move by the difference. It notices a change by the number, the size and the times of a file. A change that leaves all of them the same, for example within one step of a coarse disk clock, is not noticed. So let no other program change private files of the project during an order. NUVO saves and shows output only after the last look, so a long output can take an order a moment longer than its time.

Do the tests need such a file? Then give `--may-read PATH`, once for each file. It is your yes for exactly this file, for the worker, the `--then` model and the check. PATH is relative to the project and taken as it stands: `*` is no pattern, and a link is refused. The file can only be read, and what a program prints of it goes to the model's provider. Copies of it are not hidden from anybody then. When an order does not end well, the end of the result file names the hidden files. Programs can read what was committed to Git earlier and what was only staged with `git add`. An app that gives its account with `--account -` decides itself: files are hidden from the order only with `--hide-secrets` or `--may-read`. The reviewer and the planner do not get them in any case.

**What to look at afterwards.** What a run writes can still start programs later, outside the box: a script, a file or folder of the project that your git settings name (`include.path`, `core.hooksPath`), or a new project with git settings of its own. So look at it first.

On Linux, debuggers such as `gdb` and `strace` do not work in the box, and a program built with AddressSanitizer needs `ASAN_OPTIONS=detect_leaks=0`.

The result file must be a plain file if it lies in the project: no link leads to it, its path does not go back with `..`, and it has no second name (a hard link). A link of your own from outside the project is followed. If nothing was started, there may be no file.

If the worker leaves programs running in its shell, NUVO ends them and can name up to five in the last paragraph of the result and in `ended_in_background` on the final JSON line. Each command is shortened to 80 characters and known keys are removed. On a Mac only known background jobs can be named.

## Check the work of a run

```sh
nuvo run --order order.txt --result result.txt --minutes 10 --check 'make test'
```

Give `--check COMMAND` once to verify the work when the model says it is done. The check starts in the project folder with a fresh Bash under the same sandbox restrictions, and what it leaves running is ended with it. Exit 0 finishes the order. If the check fails, NUVO sends the model its exit status and up to the last 8 KB of output and asks it to repair the cause. The third failure ends the order; with `--reviewer` the count starts again after each repair for the reviewer. If the computer has [a guard](#a-guard-of-your-own), NUVO asks it about the command first. A check that cannot even start, for example because the guard refuses it, ends the order at once, and the result says why. With a check that has one of the words above, the run does not start.

When the model needs an answer from you, its last line starts with `QUESTION FOR THE LEAD:`. If the order changed files or ran a command that could, NUVO runs the given check once, with no repair after it, and ends with the question and exit code 6. The result file ends with a line naming the last check run and how it ended; with `--reviewer` the last review has a line there too, and the newer of the two comes last. The time limit covers the check, any repairs, the plan and every review.

### A second model

A second model can judge the finished work, another one can plan it before, and another one can start over when the check stays red. All must be in the list `NUVO_MODELS`, at the same address and with the same key as the first:

```sh
export NUVO_MODEL=first-model
export NUVO_MODELS='[{"id":"work/first-model","format":"chat_completions"},{"id":"work/second-model","format":"chat_completions"}]'
nuvo run --order order.txt --result result.txt --minutes 10 --check 'make test' --reviewer second-model
```

`work` is a name of your choice for the account. `format` is `chat_completions` or `responses`; `messages` is not possible in this list.

**`--reviewer MODEL`** has a second model judge the work after the check has passed. It must be another model than the worker's. This costs a second model's usage, reported with that model's name. The reviewer gets the order, check details and the project's `AGENTS.md` as it was before the work, but not the worker's words. It inspects the change itself in a fresh chat and a read-only project; only its own home folder and its own folder for temporary files can be written. It asks for repairs when something the order asks is missing or wrong, when something broke, or when the change is a danger; matters of taste and cases that nobody meets are no reason. Only `ACCEPT` on its final line finishes the order; a quoted or blank answer never does. `REPAIR` on a line of its own sends the findings to the worker, which repairs and is checked and freshly reviewed again. The second `REPAIR`, or a second answer without a verdict, ends with `review_failed` and exit code 7; the result file keeps the open findings and ends with a plain review line. If the reviewer cannot be asked, refuses or is filtered, the order fails rather than being accepted.

In a Git project, NUVO keeps the starting state outside the worker's box and includes the changes since that point in each order review, including after a repair. The comparison skips paths that can hold secrets, copies of such files, and untracked files that Git ignores. It lists files whose patches are too large to include. The reviewer can still read files and run commands. Without a usable starting state, NUVO warns the reviewer that `git diff` may show changes from before the order.

In both kinds of review, NUVO hides private project paths such as `.env`, and [the same files under other names](#private-files-and-other-models), from Bash and the file tools. If NUVO cannot finish checking the project for private paths, it tells the reviewer to use the read tool. Git history can still show content committed earlier.

**`--planner MODEL`** has another model read the project before the work and write a short plan, so a strong model can plan and a cheaper one do the work. It must be another model than the worker's; it may be the reviewer's. It gets the order and the project's `AGENTS.md` in a fresh chat and a read-only project, like the reviewer. The worker gets the order and the plan, and the order decides where they differ; the reviewer does not see the plan. If the planner cannot be asked, refuses, is filtered, is cut short or answers nothing, the order fails before anything was changed. If the order needs a decision of yours, the planner's answer ends with a `QUESTION FOR THE LEAD:` line and the order ends with that question; the result file holds that line.

**`--then MODEL`** has another model start over when the check stays red. It needs `--check` and a project in Git. After the third red check NUVO puts the files back as they were before the order, from its own copies, and gives the same order to the other model, which hears nothing of the first try. It thinks as hard as its own entry says, not as the first model: the first level in `"efforts":["high"]`. Without one the provider decides, and some models then do not think at all. Time limit and account stay the same, so both together cost what `--minutes` and your provider's limit allow. Whoever counts the `usage` lines and stops the order at a sum counts both models: the second one gets no sum of its own. If the second model passes the check, its work stays, also when a repair that the reviewer asked for is stopped later. If it does not pass, or is stopped before, the project is again as the first model left it, with the first answer. The result file and the last line say whose work it is. A question, or a provider that refuses or filters an answer, also one of the planner or the reviewer, ends the order without another model. NUVO never touches files that Git ignores, so what the first try built is still there. If somebody else changed a file meanwhile, NUVO puts nothing back and the second model does not start; what changes while a command of the order runs counts as done by that command. The reviewer must be a third model, and a Fusion partner cannot be used at the same time.

## For programs that start NUVO

If the program that starts NUVO ignores the signal SIGCHLD, NUVO switches it back on for itself, so every command still reports its result and its exit code.

`nuvo choose` picks the best-priced connected model for a Cortex job. The caller brings the measured numbers in the question's `table` field.

`nuvo plan … --json` prints one JSON object per line. `sign-in` first says `{"type":"open","url":…,"port":…}`, so that the app can open the page, and at the end `signed_in` or `failed` with a `reason` and a `message` for the person. A `note` with a `message` may come between and does not end the sign-in, for example when a pasted address does not fit. The app may write the address of the browser's last page to the command's input, as one line. Give each account an `XDG_DATA_HOME` of its own, and name it in `_kaidera/providers/set` as `"plan":"chatgpt","planDataHome":…` in place of an address and headers.

An app starts `nuvo answer --account -` and writes one JSON object to its input: the `question`, the `account` as in `_kaidera/providers/set`, the `model` as `ACCOUNT/MODEL`, and an `effort` if the person chose one. The last line of the output is a JSON-RPC response with the `id` 1: its `result` holds the `text`, or its `error` a message for the person. What the call used comes before it as `_kaidera/usage` with the purpose `text`.

`nuvo run --order` prints one JSON object per line. Its `type` is:

| `type` | What it tells |
|---|---|
| `start` | the version in `nuvo`, the `model` and its `effort`; with a subscription its name in `plan`; `words` is a short sign of the tools and fixed sentences the model gets, so that you see whether two recordings can be compared; with `--emx`, `emx_rules` names the ids shown; `may_read` lists the paths given with `--may-read` |
| `text` | what the model says, in `text` |
| `tool_call`, `tool_result` | what it does: `id`, `name` and `arguments`; then `id`, `ok` and `result`, and `refused` if NUVO said no |
| `usage` | one model call: `id`, `at`, `model`, `purpose` (`answer`, `shorten`, `plan`, `review`, or in Fusion also `look`, `talk`, `help`, `check` and `takeover`), the tokens in `usage`, and `cost` if the provider names one. When a call breaks off before the provider sent any numbers, NUVO counts it itself where it can and writes `"estimated": true` beside the tokens; otherwise it has no line. |
| `step` | one Fusion row, first `in_progress` and then `completed` or `failed`. Both lines give its `id`, `turn`, `step`, `model`, `attempt`, `title` and `status`. |
| `plan` | `ok`, `model` and `seconds` of the planner |
| `check` | `try`, `ok`, `exit` and `seconds` of a check; `exit` is `null` if there was no exit code |
| `review` | `try`, `ok`, `model` and `seconds` of a review |
| `start_over` | with `--then`, after a check that stayed red: `ok`, the `model` that starts over with its `effort`, the one it comes `after`, and `why` |
| `end` | the last line, with `message`; `reason` is `finished`, `question`, `failed`, `not_started`, `time_limit`, `stopped`, `check_failed` or `review_failed`; `spent` lists each model with its `calls`, its tokens as in `usage`, and `cost` if the provider named one for every call; with `--then`, `model` names whose work is in the project; `hidden` lists files that were hidden from the programs, at most 100, when the order did not end well; `silent_boxes` lists up to 100 closed boxes that gave no sign of life, with UTC time (`at`), seconds waited (`seconds`), and whether a new one started (`replaced`) |

In a chat, NUVO tells the app after each model call in a `_kaidera/usage` notification what the provider counted (all zeros: the provider sent no numbers; a call that broke off before any numbers came is told with NUVO's own count and `"estimated": true`, or not at all). Its purposes are those of the table above, and `choose` when `/model auto` picks a model. `_kaidera/providers/disable` with `"reason":"budget"` ends a turn before its next call and says that the budget is used up.

An app that sends `"kaidera/background": true` in the `_meta` of its client capabilities hears what the commands of a chat left running. `_kaidera/task_backgrounded` names a program in `update`, with its `task_id` and `description`. `_kaidera/task_completed` says that it has ended, with the same two in `update.task_snapshot`; `explicitly_killed` is true if the app stopped it. These messages have the form that Grok uses for the same thing.

`_kaidera/task/kill` with `sessionId` and `taskId` stops a program and the children NUVO can identify. A child can still be identified after the parent exits if it stays in the program's own process group. A Mac also remembers the first parent of a child, so NUVO finds it there after a parent that NUVO has seen ended. On Linux, when a program shares a process group, NUVO leaves a child alone if it starts and loses its parent between checks, because NUVO cannot identify it. The answer is then an error that names it. It does not end the whole group at once, because the chat's shell and its other background programs can be in the same group. If such a child goes on running, close the chat. As soon as the current answer has stopped, NUVO ends the shell and the programs that are still in its group; a program that runs as another user you have to end yourself. Stopping takes up to about three seconds, and at most about ten when a program keeps starting others on a busy computer. The `outcome` in `result` is `killed` or `already_exited`. If processes are still running or NUVO cannot check whether they ended, `result` is null and `error` says what happened.

If Stop cannot end a child it identified, the program stays on the list. You can try Stop again after reopening the saved chat. On Linux, if Stop froze a child that may still be there and could not send the signal to end it, NUVO tries to let the child go on and reports it if that fails. After a Linux restart, NUVO treats a program saved with a boot ID from before the restart as ended.

An app that sends `"kaidera/messages": 1` in the `_meta` of its client capabilities gives the model of a chat the tool `send_message`. NUVO then asks the app with `_kaidera/message/send` and `sessionId`, `requestId`, `to` (`lead`, a name or an address), `kind` (`handoff`, `question` or `status`), `subject` and `text`. When the message is stored, the app answers in `result` with its number as `id` (`msg_…`), the receiver in `to`, and `"waiting": true` if it is read later; otherwise with `error` (`unknown_receiver`, `not_allowed`, `invalid` or `not_stored`) and one plain sentence in `message`. The model reads “Stored” only with that number. Without a clear answer in 30 seconds it reads that nothing is confirmed, and the same words go out again with the same `requestId`, so the app stores them once. Orders, reviewers, partners and councils do not have the tool.

### When a provider stops an answer

If an answer has no proper end, NUVO shows what the provider said about it, for example `The provider says: “…” (response.failed, cyber_policy, request req_123)`. The `end` line of a run, the `data` of an error in a chat and the file `<chat>.stops.jsonl` beside the chat have the same as fields. Each is there only if the provider sent it:

| Field | What it tells |
|---|---|
| `providerEvent` | the last event of the answer, or the HTTP status |
| `providerReason`, `providerCode` | the finish, incomplete or stop reason; the error code |
| `providerFilters` | which filters stopped it |
| `providerWords` | the provider's own words. If they repeat a part of your request, they are left out, and `providerWordsLeftOut` is `true`. |
| `requestId` | the number of the request, for the provider's support |
| `plan` | the subscription that was asked, for example `chatgpt` |
| `safetyStop` | `true`: a filter or a safety check did it |
| `refused` | `true`: the model itself refused |
| `unexplained` | `true`: the provider gave no reason, so it may have been a filter |

After a safety stop, a refusal or an end without a reason NUVO does not send the request again by itself, also not to another model: `/model auto` does not pass it on, and in Fusion the partner does not take over. If it was the summary of a long chat, the message ends there and the chat stays as it is. In a chat, no model sees a message again that a filter stopped.

In Fusion the message also ends when this happens to the partner, whatever step it is in. A finished answer of the leading model stays. Unfinished work is not continued, and after a takeover the leading model's files come back first. The person reads one line that names the partner, gives the provider's words and says that it can be a false alarm. It stands at the head of the finished answer, if there is one. An order ends as `failed`, without its check and its reviewer. The `end` line of a run, and the result of the message in a chat (`_meta.kaidera`, or `data.kaidera` of an error), have the fields above and the `model` as `partnerStopped`. The `end` line also has `safetyStop`, `refused` or `unexplained` itself.

## What it asks, and what not

In a chat, NUVO sends its questions to the app.

**Full access in KOS asks nothing.** When the chat in KOS is set to Full access, NUVO sends none of the questions below, also none about a file that may hold secrets. Instead it hides the values of such files: of the private files of the project (the names listed below) and of one that a command or the read tool names elsewhere. The command runs, the model gets `[key removed]` (or `█`) in place of a value, and one line under the result says so. NUVO refuses a `write` or an `edit` that would put this mark into a file, but not a command that writes it. Hidden are the values of `NAME=value` and `name: value` lines, the strings of a JSON file, the body lines of a key file, the password inside an address and a lone token, of at least 8 characters, but no numbers and no paths. Under a name that does not speak of a key or password, **everything stays visible except a run of 12 or more letters and digits mixed** (and nothing with an `@`); do not rely on the hiding for a password of words kept under such a name. Not hidden: an older value from the history of Git (`git show`, `git log -p`, `git diff` after a key was changed), a value in another form (base64, hex, reversed, cut into pieces, split over lines, partly shown or with escapes), a value in a picture, a secret in an address without a password part, a file that a command reaches without naming it (through a variable, `cd` and a pattern, or a script, outside the project), what another program sends elsewhere or writes into a file, a value that a command creates and shows before NUVO could read it in its file (in a background job, for example), and files over 256 KB, more than 200 private files or a search longer than 5 seconds; NUVO says so under the result when it passes such a limit. A guard rule that you wrote yourself still asks, and the question names it. The rules that come with KOS (the Default) do not ask under Full access. One limit, with KOS up to 0.2.30: when a rule of the Default and a rule of yours both ask about the same command, the guard names only the first, and NUVO does not ask. When the guard asks about deleting a folder, NUVO counts it first: with more than 20,000 files and folders (with KOS 0.2.31 or newer: more than 1,000,000), more than 3 seconds of counting, more than 20,000 with a private file among them (outside `.git` and `node_modules`), or when it cannot name the target for sure (anything but a plain `rm`), the command is not run and the model is told to delete in smaller parts. NUVO reads the choice from KOS's own records before each question; when it cannot read it, or your KOS profile belongs to a team in the cloud, it asks as on every other setting.

Some other apps can be set to answer for you, often also under the name “Full access”; then you see none of the questions below.

NUVO marks each question about something that may hold secrets (the files named below, also through a link, a second name, a pattern or a variable) with `"_meta": {"kaidera/private": true}` in `session/request_permission`. An app that says yes by itself, or works with nobody there, should answer such a question with no. The mark helps only with an app that knows it. The mark is only for a private file that NUVO knows of. A command that it cannot look through, for example in a very large folder or on a slow drive, is asked about without the mark, so such an app lets it run. NUVO does not see what a script or a test of the project reads, and a command can see the secret variables of the app that started NUVO.

- Reading a file needs no question, also outside the project, except the files with the names below.
- Changing a file inside the project asks, once or for the whole chat, as you choose. The question shows the proposed change. The app shows each change. Use version control.
- Commands that only look, such as `ls`, `git status` or a search with `rg` or `grep`, need no question. They run in a shell of their own that starts clean, without what earlier commands or the project set up, and git starts no hook. NUVO asks all the same when the name leads to a program of the project, or when git could start one: because a setting of the project names it, or because there is another project inside (a submodule). If your whole home folder is the project, the programs in it count as programs of the project. Programs that your own settings of git name, such as `git-lfs`, start as they always do, unless the setting could lead into the project.
- Other commands ask, and you can allow them once, for the whole chat, or with “Always in this project” for that exact command in the same folder across chats, even after the project's files change. A new folder in the place of an old one starts without it. Without a saved approval, a reopened chat asks anew. Type `/allowed` to see saved approvals for this project or `/allowed clear` to remove them.
- In an app that takes messages, the model can send one to its lead without a question; a message to anybody else asks every time and shows its words.
- These ask every time:
  - commands with a word such as `rm`, `sudo`, `curl`, `push`, `publish` or `--force`, the same words that an order refuses;
  - changing a file outside the project, in a `.git` folder, or one that has a second name (a hard link). The question names the real file and shows the change;
  - opening or changing a file that usually holds secrets: `.env` and names that start with it (not `.example`), names that end in `.pem`, `.key`, `.p12`, `.pfx`, `.p8`, `.ppk`, `.jks`, `.keystore` or `.kdbx`, files of data (`.json`, `.yaml`, `.toml`, `.txt`, `.ini`, `.conf`, `.cfg`, `.properties`) whose name speaks of a service account, an API key, a private key, a token, a secret or a password, such as `service-account-key.json`, but not in a folder of translations (`locale`, `locales`, `i18n`, `l10n`, `lang`, `translation`, `translations`) and not with the word `example`, `sample`, `template` or `schema` in the name, `terraform.tfstate`, copies of these with an ending such as `.bak`, `.old` or `.1`, names that start with `id_rsa`, `id_ed25519`, `id_ecdsa`, `id_dsa`, `credentials` or `.credentials`, `secrets.yaml` and the like, `.netrc`, `.npmrc`, `.pgpass`, `.pypirc`, `.my.cnf`, `.vault-token`, `.git-credentials`, `.docker/config.json`, `gh/hosts.yml`, the sign-in files of other coding programs (`.codex/auth.json`, `oauth_creds.json` and the like), and everything in `.ssh`, `.gnupg`, `.aws`, `.azure`, `.kube`, `.config/gcloud`, `.secrets` or `.private`. Source code in a folder named `credentials` (`.rs`, `.ts`, `.py` and the like, but no shell script) is read like any other file. NUVO also asks when a link or a variable of an earlier command leads to such a file, when `grep -r`, a pattern such as `cat .e*` or a type such as `rg -t py` or a hidden folder that `rg` is given would open one, when `find` or `ls -a` hands one on (`find . -type f | xargs cat`), and when a command compares two whole folders. If the words of a command do not say which files it reads, because of a variable, a loop, a command inside the command, a list from another command or a setting such as `dotglob`, NUVO puts in the values it knows; for the rest it looks whether a private file lies where the command could reach it, asks if there is one, and says that it cannot see which files are read. A file with a second name on the disk (a hard link) is compared with the private files of the project and with those at their usual places in your home, and NUVO asks when it is one of them; it does not know a private file that lies elsewhere, such as in another project. When NUVO cannot look at everything a command or a file names within two seconds, for example on a slow network drive, it asks as well and says that this is the reason. It knows these names only: it reads another file with a secret in it without a question, also a copy with an ordinary name. For a search with `rg`, files that `rg` itself leaves out (hidden ones and those that git ignores) bring no question, unless a flag such as `--hidden` or `-uu` has it open them. The changes that git shows, and what a script or another program reads by itself, can hold lines of such a file. It does not know every program that shows files, only the usual ones.
- A command you allow runs with your own rights and sees the environment NUVO was started with, except the address, key, format, model, list of models, effort and context size you gave NUVO. The chat's worker runs without a closed box. If other keys are in that environment, a command can see them.

In a run from an order file nobody can answer. The closed box is the limit there, and NUVO refuses what it would otherwise ask every time.

When a `bash` command reaches its time limit, NUVO stops it and tries to keep the shell, its folder, its variables and earlier background jobs. This also works in an order's sandbox. If Bash cannot recover within five seconds, NUVO resets it and says what may have been lost. Set `timeout` in seconds, up to 3600, or start a long job with `&` and send its output to a file. In a chat a command that only looks around uses its own shell, which ends on timeout.

When a command finishes after 60 seconds or more, its result tells the model how long it took and suggests running a slow command in the background.

A program that a command left running, such as a web server, ends with NUVO. With the next message NUVO tells the model what has ended since its last answer, so that it starts the server again and does not name one that is gone.

## A guard of your own

The owner of a computer can have every tool call checked by a program of their own. Create `/etc/nuvo/guard.toml`:

```toml
program = "/absolute/path/to/guard"
timeout_seconds = 10 # optional: 1 to 60, 10 if left out; at the start of a chat never more than 10
```

The file, the program and every folder above them must belong to root, and only root may write to them; a folder like `/tmp`, where everybody may only change their own files, is accepted above them. NUVO checks this. The guard starts with a small environment: `HOME`, `USER`, `LOGNAME`, `LANG`, `LC_*`, `TZ`, `TMPDIR`, `XDG_RUNTIME_DIR`, `XDG_CONFIG_HOME`, and a `PATH` with only the system's folders (`/usr/local/bin`, `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin`). Call other programs, such as those of Homebrew, by their full path. NUVO ends it with everything it started; what it moves to the background as a service of its own, it has to end itself. In a run from an order file the guard works outside the closed box: `HOME` is your own home folder, or `/` if that lies in the project, where the model can write, and `TMPDIR` is `/tmp`. Do not let it load files of the project.

**Before each tool call** the guard gets a JSON object on standard input:

```json
{"hook_event_name":"PreToolUse","session_id":"...","cwd":"/project","tool_name":"bash","tool_input":{"command":"ls"},"harness":"nuvo"}
```

The form is that of the `PreToolUse` hooks many harnesses know. The tools are NUVO's own:

| `tool_name` | `tool_input` |
|---|---|
| `read` | `path`, `offset`, `limit` |
| `write` | `path`, `content` |
| `edit` | `path`, `edits`: a list of `oldText` and `newText` |
| `bash` | `command`, `timeout` in seconds |
| `mcp` | `server`, `offset` and `query` for a list, `tool` for a schema or call, `arguments` for a call |
| `recall`, `remember`, `emx` | `query` or `id`, `text`, `question`: only with Cortex, or `emx` with a file of rules named in `NUVO_EMX_FILE` |

NUVO accepts `cmd` for `command`, including a list of shell words whose last word is the command. A tool answer names arguments it did not use, and a picture answer names its file. After an edit, the answer can show the changed lines and their numbers. For a missing project file, NUVO can name nearby matches or folder entries. It leaves out hidden, private and ignored names. With a guard configured, NUVO reports only the missing file.

The shell of a chat stays open, so a command can name a file by a variable that an earlier one set. For such a `bash` call the object also has `variables`, for example `{"F":".env"}`: each name after `$` or `${` in the command that is set before it runs, with its value. Such a value can be a secret, so do not write it down.

`cwd` is the folder in which the action runs. For `bash` it is the folder that the shell last reported, and a command can change that report, so do not allow more because of it. `PROJECT_DIR` in its environment is the project folder; use this name. A guard from before 0.2.24 reads `CLAUDE_PROJECT_DIR`, which has the same value for a time. That old name goes at the earliest with the first NUVO after 1 April 2027, and only after NUVO has said in at least two releases, at the start, that a guard still reads it. It answers with:

- exit code 0 and nothing printed: no opinion.
- exit code 0 and `hookSpecificOutput` with `hookEventName` `PreToolUse`, a `permissionDecision` of `allow`, `ask` or `deny`, and if you like a `permissionDecisionReason`. After `allow`, NUVO still asks what it would have asked. In a run from an order file `ask` counts as no.
- exit code 2: no, with the reason on standard error.

If the settings are wrong, the guard fails, or it ends without a word before NUVO could hand it the whole request, the tool call is held. The guard sees the text of a command, not what a script makes of it.

**At the start of a chat or an order**, when a saved chat is opened again and after a chat was shortened, NUVO asks the guard for the rules that hold here. It calls it with the two words `nuvo Start` and this object:

```json
{"hook_event_name":"SessionStart","source":"startup","session_id":"...","cwd":"/project"}
```

`source` is `startup`, `resume` or `compact`. The guard prints the rules as plain text, or as `additionalContext` in `hookSpecificOutput`, or nothing. NUVO tells them to the model. If the guard fails here, the chat starts all the same and one line says so. Rules that leave the model no room to work are refused with a message; choose a model with a larger context then.

The file `AGENTS.md` of the project is told to the model too, as notes of the project, if it is a plain file of the project and not longer than 32 KB. Another one is not read, and the model is asked to tell you so. It cannot replace the rules of the guard. Both are words to a model, which can still be misled; what must never happen belongs into the check before each tool call.

Without the file, NUVO works without a guard.

## Skills

Put each skill in its own folder with a `SKILL.md`. Start the file with a head between two lines containing `---`. Give it a `description` and, if the name should differ from the folder name, set `name`. Use up to 64 lowercase letters, digits or hyphens for the name.

NUVO looks in your home folder first, in `.agents/skills` and then `.claude/skills`, and then in those same places in the project. When names match, NUVO uses your own skill and leaves the project's copy out. NUVO still reads `.claude/skills` for now: move those skills to `.agents/skills` in the same place. It reads no other folder of a single program and says once which skills lie there. It checks up to 200 folders in each skill directory, not counting files, and skips a skill whose head exceeds 8 KB. A folder in your home can link to another folder in your home. An order sees only skills already visible in its closed box.

The model sees a list of names, short descriptions and paths, up to 100 skills and 16 KB. It reads the file when the work fits. Type `/name` followed by what you want done to give the model that skill for the turn. If the skill is too long for the model, NUVO cuts it and adds one line that says how much was left out. More than 64 KB of a skill is never given at once; a line then tells the model to read the rest in the file. A description longer than 300 characters is cut, and a skill without a description is left out. The chat keeps what you typed. Set `disable-model-invocation: true` to leave a skill out of the model's list, or `user-invocable: false` to leave it out of the app's slash commands. NUVO refreshes the app's commands after you sign in to Cortex.

NUVO reads project skill files only when they are plain files inside the project. It leaves out hard links, links out of the project and paths reserved for secrets. A project skill cannot replace the rules of the computer. The guard checks reads made to use a skill. Reading files in a listed home skill folder needs no extra permission. Changing a file outside the project still needs permission.

## Long chats

With a known context size, NUVO shortens a chat before it is full: at 180,000 tokens, or earlier with a smaller model, so that 16,384 tokens (or a quarter of the context, if that is less) stay free. Without a known size it also shortens at 180,000 tokens, and earlier when the provider says that the chat is too long. When the provider takes only so many tokens in a minute, NUVO shortens already at half of them, so that a second step fits into the same minute, and never sends a chat that is larger than the whole limit. If the chat cannot be made to fit, nothing is sent, and NUVO names both numbers and says what to do. Name the limit with `NUVO_TOKENS_PER_MINUTE`, or with `tokens_per_minute` for each model in `NUVO_MODELS`. NUVO also learns it from the header `x-ratelimit-limit-tokens` of the provider's answers, for this chat; it does not believe a header below 32,768. The smaller number counts. When the provider goes on refusing a chat although it is smaller than the size the app names, NUVO tells you and counts with the smaller size until your message is answered. When the model asks only for the same things again after each summary, NUVO stops and says so: after three such rounds if the model never got to see what it asked for, otherwise after nine. It also says so when your last message alone is too long. What you said and has no finished answer yet stays word for word beside the summary; only when it would take more than a quarter of the room its middle is left out. When the chat is shortened and programs of the chat still run in the background, the model reads once which ones ran at that moment; what ends later it is told as before. The full history of a chat stays on disk in `~/.local/share/nuvo/chats`, with the tool answers. Only you can open it. NUVO does not delete it; delete the files yourself when you no longer need them. A run from an order file keeps no chat history.

If NUVO says that the disk is full, or your share of it is used up, make room first. A message that NUVO refused can then be sent again. If NUVO had already begun to work, ask it to go on instead: your message is saved, and only the last answer may be missing.

When Bash prints more than fits in its answer, NUVO usually shows the beginning and end and, if it can save the output, gives the path to a private file. Use `read`, `grep` or `sed -n` on that path to find a missing line. The files lie outside the project, under the computer's temporary folder or `/tmp`, in `nuvo-output-USERID/chat-...`. NUVO removes known provider secrets before saving and keeps only the last state of each progress line. NUVO also hides passwords and values that look like tokens before the @ sign in addresses printed by commands. Each file holds at most the first 50 MB; each output folder holds up to 200 MB, removing the oldest files first. Copy what you need before it is removed or the chat or order ends. After a crash, NUVO tries to remove leftovers on a later start with the same temporary folder. Output from a partner's check in a copy goes away with the copy.

After a crash, the next start of NUVO also removes copies that Fusion left in NUVO's own folder. On a Mac it removes the folder of a closed box once that has not changed for an hour. When something is mounted in a folder that NUVO removes whole, in any of its places, NUVO does not touch it: the removal ends there, and the rest of the folder stays.

A server on your own computer may read less than the model could. Ollama often starts with 4,096 tokens and then leaves out the oldest messages without a word. NUVO sees that in the server's token counts, tells you once, and from then on shortens the chat in time. To give Ollama a larger window, set `NUVO_CONTEXT_WINDOW=32768`, or the model's `contextWindow` if your app has such a setting. Or let the server read more (for Ollama: `OLLAMA_CONTEXT_LENGTH=32768`), start it again and open a new chat. A larger window uses more memory.

When the provider has taken a message and the model sends no word for 45 seconds, NUVO tells you and goes on waiting; when nothing at all comes for five minutes, it stops and asks you to send the message again or to choose another model. Some providers send signs of life while a model thinks; then NUVO waits up to 30 minutes.

### When a provider is full

When a provider has no capacity or gets too many requests, NUVO tells you once which of the two it is, waits and asks again by itself, for up to 10 minutes for one request (a member of a council: three and a half minutes). The waits grow from two seconds to about a minute, or are as long as the provider asks. Stop ends the wait at once, and a run keeps its own time limit. After that NUVO says how long it tried; then send the message again later, or choose another model with `/model`. If the provider asks for a single wait of more than 10 minutes, NUVO does not wait and tells you until when. It never waits for an empty balance, a used-up quota or a request that is larger than the limit itself. In a chat it does not ask again once you have read a part of the answer or of the model's thoughts. This wait never leads to another model.

For each message or run in which a provider failed, NUVO adds one line to `faults.jsonl` in its own folder (`~/.local/share/nuvo`, or `NUVO_HOME`), also when it went on by itself. An empty answer is no such fault. Only you can open the file. At about 1 MB it becomes `faults.old.jsonl`, in the place of the one before. NUVO sends it nowhere. A line holds only numbers and fixed words:

| Field | What it tells |
|---|---|
| `time`, `program`, `version` | when the message or run ended (UTC), `nuvo` and its version |
| `model` | the model as the app names it, without the account before it, or `other` if the name is long or has unusual characters |
| `kind` | the last fault: `no_capacity`, `too_many_requests`, `quota_used_up`, `sign_in_refused`, `content_filter`, `model_not_found`, `request_too_large`, `time_out`, `line_cut`, `answer_broken_off`, `not_available` or `unknown` |
| `status`, `code` | the HTTP status and the error code, if there was one; a code that NUVO does not know is `other` |
| `size` | the request in tokens, estimated: `under_50k`, `50k_to_200k`, `200k_to_500k` or `over_500k` |
| `tries`, `waited` | how often NUVO asked in the requests that met a fault, and how many seconds it waited between them |
| `ended` | `went_on`, `given_up` or `stopped` (by you, or by the time limit of a run) |

No word of the provider or of the chat, no address, key, account, path or request number is in it.

## With Kaidera

If a program named `cortex` is in your `PATH`, NUVO takes it for Kaidera's Cortex, a memory for teams. It starts it with `boot` each time a chat opens, to learn which worker (a named agent of the team) works there. If the app has not chosen one, write `boot <worker>` as the first line of a message. NUVO can then recall and save notes of the project and look up the rules of the team. It saves notes without asking. In a run from an order file Cortex is not used. NUVO works without it.

## Build it

You need `git`, a C compiler and [Rust](https://rustup.rs): on Rocky and RHEL `sudo dnf install git gcc bubblewrap`, on Ubuntu and Debian `sudo apt install git build-essential bubblewrap`, on a Mac `xcode-select --install`. `rust-toolchain.toml` names the version of Rust.

```sh
git clone https://github.com/Kaidera-AI/NUVO
cd NUVO
cargo build --release --locked -p nuvo-cli
./target/release/nuvo --version
cargo test --workspace --locked
```

The tests also use the programs `ps` and `cmp`. A very small Rocky or RHEL lacks them: `sudo dnf install procps-ng diffutils`.

In a container the tests of the closed box fail, unless it may make namespaces of its own.

If you hand the program on, put the licences of everything built into it beside it. From the repository, run `cargo run --offline --locked -p nuvo-notices -- x86_64-unknown-linux-gnu THIRD-PARTY-LICENSES.txt` (on a Mac, use `aarch64-apple-darwin`).

## Security

Please report a weakness privately, not in a public issue: [SECURITY.md](SECURITY.md) says how.

## Licence

Apache License 2.0, in [LICENSE](LICENSE). [NOTICE](NOTICE) names the code adapted from others, [CREDITS.md](CREDITS.md) the work NUVO learned from.
