# Contributing to Hermes Desktop

When you send a message, the desktop shows the conversation, the gateway manages the active chat, and the engine runs the model and its tools. The session library gives the desktop and gateway a shared catalog of chats and projects. The gateway also handles messages from services such as Slack and Telegram.

## Run your first test

Start with stable Rust, Git, and the native compiler and linker for your platform. The [platform prerequisites](README.md#build-from-source) cover compiler setup and the additional tools for building the desktop app.

From the root of your checkout, run:

```sh
cargo test --locked -p hermes-library --lib tests::title_comes_from_first_prompt_and_user_rename_is_retained -- --exact
```

On the first run, Cargo may need network access to fetch the locked dependencies before compiling them. Look for `1 passed`. This test uses a temporary data directory and an example transcript, so you can run it before setting up a model account or starting the app. If Cargo reports `0 tests`, check the selector, including the `tests::` prefix. For a missing compiler or linker, check the platform prerequisites above.

To change how chat titles work, open the [title test](crates/library/src/tests.rs) and search for its name from the command. It checks that the title comes from the first prompt and that a manual rename survives later updates. The implementation is in [`Library::touch_session` and `Library::rename_session`](crates/library/src/lib.rs). Add your case to the test, rerun it, then run the session library suite:

```sh
cargo test --locked -p hermes-library
```

## Find the code for your change

Use the [maintainer map](docs/maintainer-map.md) to go from a change to the owning code and its tests. [How a chat runs](docs/architecture.md) follows a prompt through the desktop, gateway, engine, and storage.

For changes to ownership, persistence, or process boundaries, check the [architecture decisions](docs/decisions/INDEX.md) and record any decision that supersedes the existing one.

## Before opening a PR

Run the tests for the area you changed. If your change affects the app or spans crates, follow [Build from source](README.md#build-from-source) for the runtime setup and run `cargo test --locked --workspace`. The [Build workflow](.github/workflows/build.yml) runs that suite on Linux, Windows, and macOS.

Describe the behavior that changed, how you verified it, and which platform you used. When a change affects setup, an interface, or a contributor workflow, update the page someone would use to learn it.
