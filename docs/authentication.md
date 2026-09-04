# Authentication

For information about Codex CLI authentication, see [this documentation](https://developers.openai.com/codex/auth).

## Inherited authentication descriptor

On Unix, a non-interactive controller can pass a ChatGPT `auth.json` payload without making a
credential file available to Codex tool commands. The controller must place one complete JSON
document on a readable inherited file descriptor greater than `2`, set `CODEX_AUTH_FD` to the
descriptor's decimal number, and close its own duplicate or write end.

Before `main`, Codex makes the process non-dumpable, removes `CODEX_AUTH_FD`, immediately marks the
descriptor close-on-exec, reads it once, and closes it on success or failure. Subsequent token
refreshes remain in process memory, so this mode does not create `CODEX_HOME/auth.json`. The
descriptor must be inheritable for the controller-to-Codex `exec`; it and the environment variable
are gone before Codex initializes its async runtime, plugins, or generated shell and tool commands.
When `CODEX_AUTH_FD` is absent, the configured file, keyring, or automatic credential store and
normal startup hardening behavior work as usual.
