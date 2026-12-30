use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use rquickjs::{Ctx, Function, Runtime, Context, Value};
use serde_json::json;

pub trait HostHandler: Send + Sync {
    /// Handles a host.invoke call from plugin JS. `params_json` is a JSON object.
    /// Returns a JSON value string on success.
    fn invoke(&self, method: &str, params_json: &str) -> Result<String, String>;
    /// Records a command registered by the plugin.
    fn register_command(&self, plugin_id: &str, command_id: &str);
}

#[derive(Clone, Default)]
struct SharedState {
    commands: Arc<Mutex<HashSet<String>>>,
}

pub struct PluginRuntime {
    plugin_id: String,
    runtime: Runtime,
    context: Context,
    state: SharedState,
}

impl PluginRuntime {
    pub fn new(plugin_id: impl Into<String>, handler: Arc<dyn HostHandler>) -> Result<Self, String> {
        let plugin_id = plugin_id.into();
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        let state = SharedState::default();

        let plugin_id_for_invoke = plugin_id.clone();
        let handler_for_invoke = handler.clone();
        let plugin_id_for_reg = plugin_id.clone();
        let handler_for_reg = handler.clone();
        let state_for_reg = state.clone();

        context
            .with(|ctx| {
                let globals = ctx.globals();

                let invoke_fn = Function::new(ctx.clone(), move |_ctx: Ctx, method: String, params_json: String| -> String {
                    match handler_for_invoke.invoke(&method, &params_json) {
                        Ok(value) => json!({"ok": true, "value": serde_json::from_str::<serde_json::Value>(&value).unwrap_or(serde_json::Value::String(value))}).to_string(),
                        Err(error) => json!({"ok": false, "error": error}).to_string(),
                    }
                })?;
                globals.set("__xuncode_host_invoke", invoke_fn)?;

                let register_fn = Function::new(ctx.clone(), move |_ctx: Ctx, command_id: String| {
                    if !command_id.is_empty() {
                        if let Ok(mut set) = state_for_reg.commands.lock() {
                            set.insert(command_id.clone());
                        }
                        handler_for_reg.register_command(&plugin_id_for_reg, &command_id);
                    }
                    Ok::<(), rquickjs::Error>(())
                })?;
                globals.set("__xuncode_host_register_command", register_fn)?;

                // Console stub
                let log_fn = Function::new(ctx.clone(), |_ctx: Ctx, _msg: Value| {})?;
                let console = rquickjs::Object::new(ctx.clone())?;
                console.set("log", log_fn.clone())?;
                console.set("warn", log_fn.clone())?;
                console.set("error", log_fn)?;
                globals.set("console", console)?;

                Ok::<(), rquickjs::Error>(())
            })
            .map_err(|e: rquickjs::Error| e.to_string())?;

        let _ = plugin_id_for_invoke; // used by closure
        Ok(Self { plugin_id, runtime, context, state })
    }

    pub fn load(&self, code: &str) -> Result<(), String> {
        let shim = Self::shim_js();
        self.context
            .with(|ctx| {
                let pid_js = format!(
                    "globalThis.__xc_pluginId = {};",
                    serde_json::to_string(&self.plugin_id).unwrap_or_else(|_| "\"plugin\"".to_string())
                );
                ctx.eval::<(), _>(pid_js.as_str()).map_err(|e| format_js_error(&ctx, e))?;
                ctx.eval::<(), _>(shim.as_str()).map_err(|e| format_js_error(&ctx, e))?;
                ctx.eval::<(), _>(code).map_err(|e| format_js_error(&ctx, e))?;
                ctx.eval::<(), _>("globalThis.__plugin_activate && globalThis.__plugin_activate();")
                    .map_err(|e| format_js_error(&ctx, e))?;
                Ok::<(), String>(())
            })?;
        Ok(())
    }

    pub fn fire_hook(&self, name: &str, payload_json: &str) -> Result<(), String> {
        let payload = if payload_json.is_empty() { "null".to_string() } else { payload_json.to_string() };
        let script = format!(
            "globalThis.__plugin_fire_hook && globalThis.__plugin_fire_hook({}, {});",
            serde_json::to_string(name).unwrap_or_else(|_| "\"\"".to_string()),
            payload
        );
        self.context.with(|ctx| {
            ctx.eval::<(), _>(script.as_str()).map_err(|e| format_js_error(&ctx, e))
        })
    }

    pub fn run_command(&self, command_id: &str) -> Result<(), String> {
        let script = format!(
            "globalThis.__plugin_run_command && globalThis.__plugin_run_command({});",
            serde_json::to_string(command_id).unwrap_or_else(|_| "\"\"".to_string())
        );
        self.context.with(|ctx| {
            ctx.eval::<(), _>(script.as_str()).map_err(|e| format_js_error(&ctx, e))
        })
    }

    pub fn commands(&self) -> Vec<String> {
        self.state
            .commands
            .lock()
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    fn shim_js() -> String {
        // Keep this aligned with XunCode's WebView plugin shim.
        r#"(function () {
  function invoke(method, params) {
    try {
      const raw = globalThis.__xuncode_host_invoke(String(method), JSON.stringify(params || {}));
      const r = JSON.parse(String(raw || '{"ok":false,"error":"empty"}'));
      if (r && r.ok === false) return Promise.reject(new Error(r.error || 'invoke failed'));
      return Promise.resolve(r ? r.value : null);
    } catch (e) {
      return Promise.reject(e);
    }
  }

  const commands = new Map();
  const hooks = {};
  function on(name, cb) { (hooks[name] = hooks[name] || []).push(cb); }

  function __reportPluginError(e, where) {
    try {
      const msg = (e && (e.stack || e.message)) ? String(e.stack || e.message) : String(e);
      console.error('[xunplugin]', where, msg);
      return invoke("ui.showError", { text: "Plugin error: " + msg }).catch(() => {});
    } catch (_) {}
  }

  globalThis.__plugin_fire_hook = function (name, data) {
    (hooks[name] || []).forEach(cb => {
      try {
        Promise.resolve(cb(data)).catch(e => __reportPluginError(e, "hook:" + String(name)));
      } catch (e) {
        __reportPluginError(e, "hook:" + String(name));
      }
    });
  };
  globalThis.__plugin_run_command = function (id) {
    const cb = commands.get(id);
    if (!cb) return;
    try {
      Promise.resolve(cb()).catch(e => __reportPluginError(e, "command:" + String(id)));
    } catch (e) {
      __reportPluginError(e, "command:" + String(id));
    }
  };

  const editor = {
    getText: () => invoke('editor.getText'),
    setText: (t) => invoke('editor.setText', { text: String(t) }),
    getSelection: () => invoke('editor.getSelection'),
    setSelection: (sl, sc, el, ec) => invoke('editor.setSelection', { startLine: sl, startColumn: sc, endLine: el, endColumn: ec }),
    insertText: (t) => invoke('editor.insertText', { text: String(t) }),
    replaceRange: (sl, sc, el, ec, t) => invoke('editor.replaceRange', { startLine: sl, startColumn: sc, endLine: el, endColumn: ec, text: String(t) }),
    getLine: (l) => invoke('editor.getLine', { line: l }),
    getLines: () => invoke('editor.getLines'),
    getLanguage: () => invoke('editor.getLanguage'),
    setLanguage: (id) => invoke('editor.setLanguage', { language: String(id) }),
    formatDocument: () => invoke('editor.formatDocument'),
    getCursorPosition: () => invoke('editor.getCursorPosition'),
    setCursorPosition: (l, c) => invoke('editor.setCursorPosition', { line: l, column: c }),
    executeCommand: (cmd) => invoke('editor.executeCommand', { command: String(cmd) }),
    openFile: (path) => invoke('editor.openFile', { path: String(path) }),
    getOpenFiles: () => invoke('editor.getOpenFiles'),
    closeFile: (path) => invoke('editor.closeFile', { path: String(path) }),
    getValue: () => invoke('editor.getText'),
    setValue: (v) => invoke('editor.setText', { text: String(v) }),
    getCursor: () => invoke('editor.getCursorPosition'),
    setCursor: (line, col) => invoke('editor.setCursorPosition', { line: line, column: col }),
  };

  const ui = {
    showMessage: (text) => invoke('ui.showMessage', { text: String(text) }),
    showError: (text) => invoke('ui.showError', { text: String(text) }),
    showWarning: (text) => invoke('ui.showWarning', { text: String(text) }),
    showInputBox: (opts) => invoke('ui.showInputBox', { title: opts && opts.title ? String(opts.title) : null, placeholder: opts && opts.placeholder ? String(opts.placeholder) : null, value: opts && opts.value ? String(opts.value) : null }),
    showQuickPick: (items, opts) => invoke('ui.showQuickPick', { items: Array.isArray(items) ? items.map(String) : [], title: opts && opts.title ? String(opts.title) : null }),
    showProgress: (title) => invoke('ui.showProgress', { title: String(title) }),
    showDiff: (opts) => invoke('ui.showDiff', { original: opts && opts.original ? String(opts.original) : '', modified: opts && opts.modified ? String(opts.modified) : '' }),
    withProgress: (opts, task) => invoke('ui.withProgress', { title: opts && opts.title ? String(opts.title) : '' }),
    addStatusBarItem: (_item) => ({ dispose: () => {} }),
    registerStatusBarItem: (_item) => ({ dispose: () => {} }),
    createStatusBarItem: () => ({ setText: () => {}, dispose: () => {} }),
    createWebViewPanel: (opts) => ({ html: opts && opts.html ? String(opts.html) : '', setTitle: () => {}, postMessage: () => {}, onMessage: () => ({ dispose: () => {} }), update: () => {}, close: () => {}, dispose: () => {} }),
    createPanel: (opts) => ({ html: opts && opts.html ? String(opts.html) : '', setTitle: () => {}, postMessage: () => {}, onMessage: () => ({ dispose: () => {} }), update: () => {}, close: () => {}, dispose: () => {} }),
  };

  const storage = {
    get: (k) => invoke('storage.get', { key: String(k) }),
    set: (k, v) => invoke('storage.set', { key: String(k), value: String(v) }),
    delete: (k) => invoke('storage.delete', { key: String(k) }),
    clear: () => invoke('storage.clear'),
    getBinary: (k) => invoke('storage.getBinary', { key: String(k) }),
    setBinary: (k, data) => invoke('storage.setBinary', { key: String(k), data: data || [] }),
  };

  const http = {
    get: (url, headers) => invoke('http.get', { url: String(url), headers: headers || {} }),
    post: (url, body, headers) => invoke('http.post', { url: String(url), body: body, headers: headers || {} }),
    put: (url, body, headers) => invoke('http.put', { url: String(url), body: body, headers: headers || {} }),
    patch: (url, body, headers) => invoke('http.patch', { url: String(url), body: body, headers: headers || {} }),
    delete: (url, headers) => invoke('http.delete', { url: String(url), headers: headers || {} }),
    stream: (url, opts) => invoke('http.stream', { url: String(url), headers: (opts && opts.headers) || {}, timeout: opts && opts.timeout || 60 }),
    webSocket: () => ({ send: () => {}, onMessage: () => ({ dispose: () => {} }), onError: () => ({ dispose: () => {} }), close: () => {} }),
  };

  const fs = {
    readFile: (path) => invoke('fs.readFile', { path: String(path) }),
    writeFile: (path, data) => invoke('fs.writeFile', { path: String(path), data: String(data) }),
    appendFile: (path, data) => invoke('fs.appendFile', { path: String(path), data: String(data) }),
    deleteFile: (path) => invoke('fs.deleteFile', { path: String(path) }),
    deleteDir: (path) => invoke('fs.deleteDir', { path: String(path) }),
    delete: (path) => invoke('fs.delete', { path: String(path) }),
    createDir: (path) => invoke('fs.createDir', { path: String(path) }),
    exists: (path) => invoke('fs.exists', { path: String(path) }),
    listDir: (path) => invoke('fs.listDir', { path: String(path) }),
    readDir: (path) => invoke('fs.readDir', { path: String(path) }),
    copy: (from, to) => invoke('fs.copy', { from: String(from), to: String(to) }),
    move: (from, to) => invoke('fs.move', { from: String(from), to: String(to) }),
    stat: (path) => invoke('fs.stat', { path: String(path) }),
    watch: () => ({ dispose: () => {} }),
    getRoot: () => invoke('fs.getRoot'),
    getCurrent: () => invoke('fs.getCurrent'),
  };

  const workspace = {
    getRoot: () => invoke('workspace.getRoot'),
    openFile: (path) => invoke('workspace.openFile', { path: String(path) }),
    findFiles: (pattern) => invoke('workspace.findFiles', { pattern: String(pattern || '**/*') }),
    onDidSaveFile: (cb) => on('onSave', cb),
    onDidOpenFile: (cb) => on('onFileOpen', cb),
  };

  const terminal = {
    run: (cmd, cwd) => invoke('terminal.run', { cmd: String(cmd), cwd: cwd || null }),
    create: (name) => invoke('terminal.create', { name: String(name) }),
    send: (input) => invoke('terminal.send', { input: String(input) }),
    kill: () => invoke('terminal.kill'),
    onOutput: (name, cb) => on('terminal.' + name, cb),
  };

  const processApi = {
    spawn: (cmd, args, opts) => invoke('process.spawn', { cmd: String(cmd), args: Array.isArray(args) ? args : [], cwd: opts && opts.cwd ? String(opts.cwd) : null, env: opts && opts.env ? opts.env : null }),
    exec: (cmd, opts) => invoke('process.exec', { cmd: String(cmd), cwd: opts && opts.cwd ? String(opts.cwd) : null }),
  };

  const settings = {
    get: (key) => invoke('settings.get', { key: String(key) }),
    set: (key, value) => invoke('settings.set', { key: String(key), value: value }),
    getAll: () => invoke('settings.getAll'),
    onDidChange: (cb) => { on('onSettingsChange', cb); return { dispose: () => {} }; },
  };

  const commandsApi = {
    registerCommand: (id, cb) => { commands.set(id, cb); globalThis.__xuncode_host_register_command(String(id)); },
    executeCommand: (id) => { const cb = commands.get(id); return cb ? Promise.resolve(cb()) : Promise.resolve(null); },
  };

  const __libCache = {};
  async function __loadLib(id) {
    id = String(id || '');
    if (__libCache[id]) return __libCache[id].exports;
    const r = await invoke('plugins.requireLib', { id });
    if (!r || !r.code) throw new Error('Library not found: ' + id);
    const mod = { exports: {} };
    __libCache[id] = mod;
    const fn = new Function('module', 'exports', 'xuncode', 'vscode', r.code);
    const res = fn(mod, mod.exports, globalThis.xuncode, globalThis.vscode);
    if (res && typeof res.then === 'function') await res;
    return mod.exports;
  }

  globalThis.xuncode = {
    editor, ui, storage, http, fs, workspace, terminal, process: processApi, settings,
    commands: commandsApi,
    hooks: { onSave: (cb) => on('onSave', cb), onFileOpen: (cb) => on('onFileOpen', cb), onEditorChange: (cb) => on('onEditorChange', cb), onCursorMove: (cb) => on('onCursorMove', cb), onSettingsChange: (cb) => on('onSettingsChange', cb) },
    libs: { require: __loadLib },
    plugins: { require: __loadLib },
  };
  globalThis.vscode = globalThis.xuncode;

  // Acode compatibility layer (minimal)
  // Acode compatibility layer (expanded)
  const __acodeModules = {};
  const __acodePluginInits = {};
  const __acodePluginUnmounts = {};
  const __acodeCommands = {};

  const acodeFsBase = Object.assign({}, fs, {
    readFile: (path, encoding) => fs.readFile(path),
    writeFile: (path, data) => fs.writeFile(path, data),
    listDir: (path) => fs.listDir(path),
    readdir: (path) => fs.listDir(path),
    lsDir: (path) => fs.listDir(path),
    delete: (path) => fs.deleteFile(path),
    deleteFile: (path) => fs.deleteFile(path),
    stat: async (path) => ({ exists: await fs.exists(path) }),
    createFile: async (path, data) => fs.writeFile(path, data ?? ''),
    mkdir: async (path) => fs.createDir(path),
    createDirectory: async (path) => fs.createDir(path),
    rename: (from, to) => fs.move(from, to),
    move: (from, to) => fs.move(from, to),
    copy: (from, to) => fs.copy(from, to),
    copyFile: (from, to) => fs.copy(from, to),
    remove: (path) => fs.delete(path),
    rm: (path) => fs.delete(path),
    unlink: (path) => fs.deleteFile(path),
    rmdir: (path) => fs.deleteDir(path),
    readText: (path) => fs.readFile(path),
    writeText: (path, data) => fs.writeFile(path, data),
    isFile: async (path) => { try { await fs.listDir(path); return false; } catch (_) { return fs.exists(path); } },
    isDirectory: async (path) => { try { await fs.listDir(path); return true; } catch (_) { return false; } },
  });
  const acodeFile = (p) => ({
    readFile: () => acodeFsBase.readFile(p),
    readText: () => acodeFsBase.readFile(p),
    writeFile: (data) => acodeFsBase.writeFile(p, data),
    writeText: (data) => acodeFsBase.writeFile(p, data),
    appendFile: (data) => acodeFsBase.appendFile(p, data),
    delete: () => acodeFsBase.deleteFile(p),
    remove: () => acodeFsBase.deleteFile(p),
    exists: () => acodeFsBase.exists(p),
    stat: () => acodeFsBase.stat(p),
    getMetadata: () => acodeFsBase.stat(p),
    lsDir: () => acodeFsBase.listDir(p),
    listDir: () => acodeFsBase.listDir(p),
    copy: (dest) => acodeFsBase.copy(p, dest),
    copyTo: (dest) => acodeFsBase.copy(p, dest),
    move: (dest) => acodeFsBase.move(p, dest),
    moveTo: (dest) => acodeFsBase.move(p, dest),
    renameTo: (dest) => acodeFsBase.move(p, dest),
    isFile: () => acodeFsBase.isFile(p),
    isDirectory: () => acodeFsBase.isDirectory(p),
    createFile: (name, data) => acodeFsBase.createFile((p.replace(/[\\/]+$/,'') + '/' + String(name||'')).replace(/\\/g,'/'), data),
    name: p.split(/[\\/]/).pop() || '',
    url: p,
  });
  const acodeFs = Object.assign(function(url) {
    const p = String(url || '');
    return Object.assign(acodeFile(p), acodeFsBase);
  }, acodeFsBase);

  const acodeSession = {
    getValue: () => editor.getText(),
    setValue: (v) => editor.setText(String(v ?? '')),
    getLine: (l) => editor.getLine(l),
    getLines: () => editor.getLines(),
    getLength: async () => { const lines = await editor.getLines(); return Array.isArray(lines) ? lines.length : 0; },
    setMode: (m) => editor.setLanguage(String(m || 'plaintext')),
    getMode: () => editor.getLanguage(),
    on() {}, off() {}, removeListener() {},
  };
  const acodeEditor = {
    getValue: () => editor.getText(),
    setValue: (v) => editor.setText(String(v ?? '')),
    insert: (v) => editor.insertText(String(v ?? '')),
    replace: (v) => editor.insertText(String(v ?? '')),
    replaceSelection: (v) => editor.insertText(String(v ?? '')),
    getSelection: () => editor.getSelection(),
    getSelectedText: () => editor.getSelection(),
    clearSelection: async () => {
      const p = await editor.getCursorPosition();
      const l = (p && (p.line || p.lineNumber || p.startLine || 1)) || 1;
      const c = (p && (p.column || p.columnNumber || p.startColumn || 1)) || 1;
      return editor.setSelection(l, c, l, c);
    },
    getCursorPosition: () => editor.getCursorPosition(),
    getCursor: () => editor.getCursorPosition(),
    gotoLine: (line, col) => editor.setCursorPosition(Number(line) || 1, Number(col) || 1),
    navigateTo: (line, col) => editor.setCursorPosition(Number(line) || 1, Number(col) || 1),
    moveCursorTo: (line, col) => editor.setCursorPosition(Number(line) || 1, Number(col) || 1),
    scrollToLine: (line, col) => editor.setCursorPosition(Number(line) || 1, Number(col) || 1),
    focus() {}, blur() {}, setReadOnly() {}, setStyle() {}, setOption() {}, setOptions() {},
    getSession: () => acodeSession,
    session: acodeSession,
    commands: {
      addCommand: (cmd) => {
        if (!cmd || !cmd.name) return;
        const fn = typeof cmd.exec === 'function' ? cmd.exec : (typeof cmd.run === 'function' ? cmd.run : () => {});
        __acodeCommands[cmd.name] = fn;
        try { commandsApi.register(cmd.name, fn); } catch (_) {}
      },
      removeCommand: (name) => { delete __acodeCommands[name]; try { commandsApi.unregister(name); } catch (_) {} },
      exec: (name, ...args) => (__acodeCommands[name] ? __acodeCommands[name](...args) : null),
    },
    on() {}, off() {}, onDidChange() {}, onDidChangeSelection() {},
  };
  const acodeEditorManager = {
    editor: acodeEditor,
    activeFile: { name: '', filename: '', id: '', location: '', uri: '', session: {} },
    files: [],
    getFile: async () => ({ ...(acodeEditorManager.activeFile || {}), name: (acodeEditorManager.activeFile && acodeEditorManager.activeFile.name) || '' }),
    addCommand: (cmd) => { if (cmd && cmd.name) __acodeCommands[cmd.name] = cmd.exec; },
    removeCommand: (name) => { delete __acodeCommands[name]; },
    on() {}, off() {}, emit() {},
  };

  const acodeCommands = {
    add: (name, fn) => { __acodeCommands[name] = fn; try { commandsApi.register(name, fn); } catch (_) {} },
    remove: (name) => { delete __acodeCommands[name]; try { commandsApi.unregister(name); } catch (_) {} },
    execute: async (id, ...args) => {
      if (__acodeCommands[id]) return await __acodeCommands[id](...args);
      return await commandsApi.execute(id, args);
    },
  };

  const acodeSettings = {
    get: (k) => settings.get(k),
    set: (k, v) => settings.set(k, v),
    update: (k, v) => settings.set(k, v),
    value: {},
  };

  globalThis.acode = {
    addIcon() {},
    setLoadingMessage() {},
    define(name, obj) { __acodeModules[name] = obj; return obj; },
    require(name) {
      if (__acodeModules[name]) return __acodeModules[name];
      const map = {
        fs: acodeFs,
        fsOperation: acodeFs,
        settings: acodeSettings,
        appSettings: acodeSettings,
        toast: (msg) => ui.showMessage(String(msg ?? '')),
        alert: (title, msg) => ui.showMessage(String(msg ?? title ?? '')),
        confirm: async (title, msg) => !!(await ui.showQuickPick(['OK','Cancel'], String(msg ?? title ?? 'Confirm')) === 'OK'),
        prompt: (title, opts) => ui.showInputBox(String(title ?? ''), opts?.placeholder || opts || '', opts?.defaultValue || opts?.value || ''),
        select: (title, items) => ui.showQuickPick((items || []).map((i) => typeof i === 'string' ? i : (i?.value ?? i?.text ?? i?.name ?? String(i))), String(title ?? '')),
        loader: { create(){ return { show(){}, hide(){}, destroy(){} }; }, show(){}, hide(){} },
        editorManager: acodeEditorManager,
        commands: acodeCommands,
        contextMenu: {
          add(name, items) {
            try {
              const arr = Array.isArray(items) ? items : [];
              arr.forEach((it, i) => {
                if (!it) return;
                const id = String(it.id || it.name || ('ctx.' + name + '.' + i));
                const title = String(it.text || it.name || id);
                const fn = typeof it.onclick === 'function' ? it.onclick : (typeof it.action === 'function' ? it.action : null);
                if (fn) { commandsApi.register('context.' + id, async (...args) => fn(...args)); commandsApi.register(title, async (...args) => fn(...args)); }
              });
            } catch (_) {}
            return () => {};
          },
          remove() {}
        },
        sideButton: function(opts){
          opts = opts || {};
          const text = String(opts.text || opts.name || 'Plugin');
          const id = 'side.' + text.toLowerCase().replace(/[^a-z0-9]+/g,'_');
          let onclick = typeof opts.onclick === 'function' ? opts.onclick : null;
          const api = {
            show(){ if (onclick) { try { commandsApi.register(id, async (...args)=>onclick(...args)); commandsApi.register(text, async (...args)=>onclick(...args)); } catch(_){} } },
            hide(){ try { commandsApi.unregister(id); commandsApi.unregister(text); } catch(_){} },
            remove(){ try { commandsApi.unregister(id); commandsApi.unregister(text); } catch(_){} },
            onClick(fn){ onclick = typeof fn === 'function' ? fn : onclick; this.show(); }
          };
          if (onclick) api.show();
          return api;
        },
        fileList: [],
        actionStack: (() => {
          const stack = [];
          return {
            push(action) { if (action) stack.push(action); return action; },
            pop() { return stack.pop(); },
            remove(action) { const i = stack.indexOf(action); if (i >= 0) stack.splice(i, 1); },
            get(id) { return stack.find(a => a && (a.id === id || a.name === id)) || null; },
            has(id) { return !!this.get(id); },
            clear() { stack.length = 0; },
            list() { return stack.slice(); },
          };
        })(),
        pushNotification: (n) => ui.showMessage(String((n && (n.message || n.title)) || n || '')),
        notification: {
          push: (n) => ui.showMessage(String((n && (n.message || n.title)) || n || '')),
          clear() {},
          get() { return []; },
        },
        EditorFile: function(path, opts) {
          this.path = String(path || '');
          this.uri = this.path;
          this.name = this.path.split(/[\\/]/).pop() || '';
          this.filename = this.name;
          this.id = this.path;
          this.location = this.path;
          this.session = {};
          this.options = opts || {};
          this.write = async () => {};
          this.save = async () => {};
          this.readFile = async () => '';
          this.remove = async () => {};
        },
        url: { open: (u) => {} },
        Url: { basename:(p)=>String(p||'').split(/[\\/]/).pop()||'', dirname:(p)=>String(p||'').replace(/[\\/][^\\/]*$/,'') },
        openFolder: { add() {}, remove() {} },
        themes: (() => {
          const store = {};
          return {
            add(name, theme) { store[String(name)] = theme || {}; },
            update(name, theme) { store[String(name)] = Object.assign(store[String(name)] || {}, theme || {}); },
            get(name) { return arguments.length ? store[String(name)] : store; },
            remove(name) { delete store[String(name)]; },
            list: store,
          };
        })(),
        editorThemes: {
          get list() { return map ? map('themes').list : {}; },
          add(name, theme) { const m = map('themes'); if (m && m.add) m.add(name, theme); },
          get(name) { const m = map('themes'); return m && m.get ? m.get(name) : null; },
          remove(name) { const m = map('themes'); if (m && m.remove) m.remove(name); },
        },
        editorLanguages: { add() {}, remove() {}, get() { return null; }, list: [] },
        fonts: { add() {}, get() { return []; } },
        helpers: { uuid(){ return 'id-'+Math.random().toString(16).slice(2); } },
      };
      return map[name] || null;
    },
    setPluginInit(id, initFn, settings) {
      __acodePluginInits[id] = initFn;
      if (settings) {
        try {
          const cmdId = 'acode.settings.' + String(id || 'plugin');
          commandsApi.register(cmdId, async () => {
            try {
              if (typeof settings.show === 'function') return await settings.show();
              if (typeof settings.open === 'function') return await settings.open();
              if (typeof settings === 'function') return await settings();
            } catch (e) { console.error('acode settings open failed', e); }
          });
        } catch (_) {}
      }
    },
    setPluginUnmount(id, unmountFn) { __acodePluginUnmounts[id] = unmountFn; },
    exec: async (cmd, ...args) => acodeCommands.execute(cmd, ...args),
  };
  globalThis.editorManager = acodeEditorManager;
  globalThis.Acode = globalThis.acode;

  globalThis.__xuncode_setActiveFile = function(meta) {
    meta = meta || {};
    const name = String(meta.name || '');
    const path = String(meta.path || meta.uri || '');
    const language = String(meta.language || '');
    globalThis.__xc_activeName = name;
    globalThis.__xc_activePath = path;
    globalThis.__xc_activeLanguage = language;
    acodeEditorManager.activeFile = {
      name: name,
      filename: name,
      id: path || name,
      location: path,
      uri: path,
      path: path,
      language: language,
      session: {},
    };
  };

  const moduleObj = { exports: {} };
  globalThis.module = moduleObj;
  globalThis.exports = moduleObj.exports;
  const __acodeCacheKey = '__xc_acode_cache_' + String(globalThis.__xc_pluginId || 'plugin');
  const __acodeCacheMem = {};
  const __acodeCacheObj = {
    uri: 'cache://' + String(globalThis.__xc_pluginId || 'plugin'),
    readText: async () => {
      try {
        if (typeof localStorage !== 'undefined') return localStorage.getItem(__acodeCacheKey) || '';
      } catch (_) {}
      return __acodeCacheMem[__acodeCacheKey] || '';
    },
    writeText: async (t) => {
      try {
        if (typeof localStorage !== 'undefined') { localStorage.setItem(__acodeCacheKey, String(t ?? '')); return; }
      } catch (_) {}
      __acodeCacheMem[__acodeCacheKey] = String(t ?? '');
    },
    exists: async () => {
      try {
        if (typeof localStorage !== 'undefined') return localStorage.getItem(__acodeCacheKey) !== null;
      } catch (_) {}
      return Object.prototype.hasOwnProperty.call(__acodeCacheMem, __acodeCacheKey);
    },
    delete: async () => {
      try { if (typeof localStorage !== 'undefined') localStorage.removeItem(__acodeCacheKey); } catch (_) {}
      delete __acodeCacheMem[__acodeCacheKey];
    },
    remove: async () => {
      try { if (typeof localStorage !== 'undefined') localStorage.removeItem(__acodeCacheKey); } catch (_) {}
      delete __acodeCacheMem[__acodeCacheKey];
    },
    readJSON: async () => {
      const raw = await __acodeCacheObj.readText();
      try { return raw ? JSON.parse(raw) : {}; } catch (_) { return {}; }
    },
    writeJSON: async (obj) => __acodeCacheObj.writeText(JSON.stringify(obj ?? {})),
  };
  let __acodePageEl;
  if (typeof document !== 'undefined' && document.createElement) {
    __acodePageEl = document.getElementById('acode-page');
    if (!__acodePageEl) {
      __acodePageEl = document.createElement('div');
      __acodePageEl.id = 'acode-page';
      __acodePageEl.style.cssText = 'display:none;position:fixed;inset:0;z-index:99999;background:#1e1e1e;color:#d4d4d4;overflow:auto;';
      document.body && document.body.appendChild(__acodePageEl);
    }
    globalThis.__acode_showPage = function () { __acodePageEl.style.display = 'block'; };
    globalThis.__acode_hidePage = function () { __acodePageEl.style.display = 'none'; };
  } else {
    __acodePageEl = { id: 'acode-page', innerHTML: '', children: [], style: {}, append() {}, appendChild() {}, remove() {} };
  }
  globalThis.__plugin_activate = function () {
    try {
      const ex = globalThis.module.exports || globalThis.exports || {};
      globalThis.__plugin_exports = ex;
      if (typeof ex.activate === 'function') {
        ex.activate(globalThis.xuncode);
      } else {
        const ids = Object.keys(__acodePluginInits || {});
        const baseUrl = 'plugins/' + String(globalThis.__xc_pluginId || 'plugin') + '/';
        for (const id of ids) {
          try {
            const fn = __acodePluginInits[id];
            if (typeof fn === 'function') fn(baseUrl, __acodePageEl, { cacheFileUrl: __acodeCacheObj.uri, cacheFile: __acodeCacheObj });
          } catch (e) { globalThis.__xuncode_error(String(e && e.stack || e)); }
        }
      }
    } catch (e) { console.error('plugin activate failed', e); }
  };

  globalThis.__plugin_deactivate = function () {
    try {
      const ex = globalThis.__plugin_exports || globalThis.module.exports || globalThis.exports || {};
      if (typeof ex.deactivate === 'function') ex.deactivate();
    } catch (e) { console.error('plugin deactivate failed', e); }
    try {
      const ids = Object.keys(__acodePluginUnmounts || {});
      for (const id of ids) {
        try { typeof __acodePluginUnmounts[id] === 'function' && __acodePluginUnmounts[id](); } catch (_) {}
      }
    } catch (_) {}
  };
})();"#.to_string()
    }
}

fn format_js_error(ctx: &Ctx<'_>, err: rquickjs::Error) -> String {
    if let Some(ex) = ctx.catch().into_exception() {
        let msg = ex.message().unwrap_or_default();
        let stack = ex.stack().unwrap_or_default();
        if stack.is_empty() { msg } else { format!("{msg}\n{stack}") }
    } else {
        err.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestHost {
        invokes: Mutex<Vec<(String, String)>>,
        regs: Mutex<Vec<(String, String)>>,
        counter: AtomicUsize,
    }
    impl TestHost {
        fn new() -> Self {
            Self { invokes: Mutex::new(vec![]), regs: Mutex::new(vec![]), counter: AtomicUsize::new(0) }
        }
    }
    impl HostHandler for TestHost {
        fn invoke(&self, method: &str, params_json: &str) -> Result<String, String> {
            self.invokes.lock().unwrap().push((method.to_string(), params_json.to_string()));
            self.counter.fetch_add(1, Ordering::Relaxed);
            match method {
                "editor.getText" => Ok("\"hello\"".to_string()),
                "storage.get" => Ok("null".to_string()),
                _ => Ok("null".to_string()),
            }
        }
        fn register_command(&self, plugin_id: &str, command_id: &str) {
            self.regs.lock().unwrap().push((plugin_id.to_string(), command_id.to_string()));
        }
    }

    #[test]
    fn loads_plugin_registers_command_and_fires_hook() {
        let host = Arc::new(TestHost::new());
        let rt = PluginRuntime::new("test.plugin", host.clone()).unwrap();
        let code = r#"
            module.exports.activate = function(ctx) {
                ctx.commands.registerCommand('hello', function() { ctx.ui.showMessage('hi'); });
                ctx.hooks.onSave(function() { ctx.editor.getText(); });
            };
        "#;
        rt.load(code).unwrap();
        let cmds = rt.commands();
        assert!(cmds.iter().any(|c| c == "hello"));
        let regs = host.regs.lock().unwrap();
        assert!(regs.iter().any(|(p,c)| p == "test.plugin" && c == "hello"));

        rt.run_command("hello").unwrap();
        let invokes = host.invokes.lock().unwrap();
        assert!(invokes.iter().any(|(m,_)| m == "ui.showMessage"));

        drop(invokes);
        rt.fire_hook("onSave", "\"/tmp/a.txt\"").unwrap();
        let invokes = host.invokes.lock().unwrap();
        assert!(invokes.iter().any(|(m,_)| m == "editor.getText"));
    }
}
