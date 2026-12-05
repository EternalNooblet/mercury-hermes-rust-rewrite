# Run your first chat

[Mercury documentation](INDEX.md)

## Connect a provider and send a message

1. Download the package for your platform from [the README](../README.md#download), or follow [Build from source](../README.md#build-from-source). Open Hermes. On the welcome screen choose **Make it yours** to continue.
2. Use the settings gear to open **Providers**. Choose **Accounts** to connect a supported account, **API keys** to save a key for a provider, or **Custom Endpoints** to supply an endpoint URL, model, and its key. Save changes before sending a chat.
3. Choose **New session** in the sidebar, select the connected model from the model picker, and send a simple prompt such as **Say hello in one sentence**. A successful send shows your message followed by a streamed reply.
4. Open the chat again from the sidebar. The saved transcript should still be there.

![Hermes Desktop welcome screen on Windows](../assets/docs/first-launch.png)

![An example prompt and reply above the desktop composer](../assets/docs/first-chat.png)

If there is no usable model, check the connected provider under **Settings → Providers** and select one of its models in the chat picker. If the UI cannot attach to a local profile or a reply was interrupted, see [local runtime and recovery](local-runtime.md#recover-a-chat-without-resending). For an isolated test of a code change, the [contributor guide](../CONTRIBUTING.md#run-your-first-test) has a local test that uses a temporary catalog.

## Respond to a tool approval

Choose **Manual**, **Smart**, or **Off** in **Settings → Safety → Approval mode** to set the local profile’s tool approval policy.

When a turn reaches a tool requiring approval, Hermes shows **Approval required** in the transcript. Read the tool name and arguments, then choose **Allow once** or **Deny**. If the connection drops while the card is open, reopen the same chat to recover its pending request. Use [the recovery guide](local-runtime.md#recover-a-chat-without-resending) if the active outcome is uncertain after a restart.

![The pending approval card showing tool details with Deny and Allow once buttons](../assets/docs/tool-approval.png)

## Use the keyboard

| Task | Windows and Linux | macOS |
| --- | --- | --- |
| Send from the focused composer | Enter | Return |
| Insert a newline | Shift+Enter | Shift+Return |
| Queue a message while a turn runs | Ctrl+Enter | Command+Return |
| Open a new session | Ctrl+N | Command+N |
| Open the model picker | Ctrl+Shift+M | Command+Shift+M |

Open **Settings → Keyboard Shortcuts** to view or customize the available bindings. A keyboard layout or an existing custom binding can change what the app displays.

![The Keyboard Shortcuts settings page with bindings grouped by task](../assets/docs/keyboard-shortcuts.png)

## Work with project files

In the composer, use the reference picker to include a file’s contents or a folder’s directory listing in your message. You can also browse into a directory to select a file. The picker quotes paths containing spaces so the complete name reaches the gateway.

If a file has both staged and unstaged edits, open **Review**, select the file, and use **Staged** or **Unstaged** to inspect each change.

## Find webhook subscriptions

Open **Connections → Webhooks** to see the profile’s subscriptions or create a new one. Choose **Messaging** on the same page to return to the messaging connections.

## KDE Plasma on Wayland

Right-click the composer to paste, or select text and right-click to copy or cut. Opening the menu keeps the composer’s selection.

On Plasma Wayland the composer uses direct keyboard input when no input method is configured. Set `HERMES_WAYLAND_IME=1` before launching Mercury to enable native composition, or `HERMES_WAYLAND_IME=0` to use direct input if Backspace or symbols stop working.

On a Plasma Wayland desktop with a primary NVIDIA GPU using the proprietary driver, Mercury selects its software renderer to avoid the GPU swapchain. Set `ICED_BACKEND=wgpu` before launch to try hardware rendering. You can also explicitly select `ICED_BACKEND=tiny-skia`.
