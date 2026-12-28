# xunplugins-core

Embedded JavaScript plugin runtime for XunCode.

This crate runs XunCode plugins in a Rust-hosted QuickJS runtime (no WebView). It provides the same `xuncode` / `vscode` global API shape as the in-app WebView sandbox and forwards host calls through a Rust `HostHandler`.

## Status

Initial scaffold: runtime, shim, command registration, hook dispatch, host invoke bridge.
