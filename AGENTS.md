# For whoever changes NUVO, person or program

NUVO is written in Rust, all of it: the program, its tools and its tests. Do not add a file in Python, JavaScript or shell. What a script would do becomes a small program in the workspace or a test.

- Build and test as in [README.md](README.md#build-it): `cargo build --release --locked -p nuvo-cli`, `cargo test --workspace --locked`. Everything must also compile for the Mac.
- Write the least code that does the job. Before you add a package, look whether the workspace already has one that does it; each new one needs a licence that `deny.toml` allows.
- A repair starts with a test that fails without it.
- A sentence that a person reads is plain and says what to do next.
- Keys, tokens and the contents of chats never go into a log, an error, a test or a commit.
- What NUVO promises about safety stands in README.md. A change that weakens a promise changes that text in the same commit.
- New files begin with the two licence lines that the other files have.

The modules below are in `crates/nuvo-chat/src`.

| Interface | Module |
|---|---|
| Provider HTTP formats | `completions.rs`, `responses.rs` and `messages.rs` build requests and read replies. |
| Model tool calls | `tools.rs` defines the tool names and arguments and dispatches calls. |
| External programs | `shell.rs` runs Bash, `guard.rs` speaks JSON over standard input and output to the owner's guard, and `cortex.rs` calls Cortex for chat memory and team rules. |
| Roles in an order | `order.rs` runs the worker and starts the planner and reviewer through `order/second.rs`. |
| Closed box | `sandbox.rs` controls file access and starts commands through `sandbox/linux.rs` or `sandbox/mac.rs`. |
