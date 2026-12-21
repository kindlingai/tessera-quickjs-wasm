//! QuickJS as a wasm guest: load a module, call an export with arrays.
//!
//! Host ABI. Strings are UTF-8 (ptr, len) in guest memory.
//! - `buf_alloc(len) -> ptr`, `buf_free(ptr, len)`.
//! - `register_module(name, source) -> 0`, `clear_modules()`.
//! - `load(name, source, memory_limit) -> status`.
//! - `call(function, context_json, desc, n) -> status`, where `desc` holds
//!   `n` entries of `[name_ptr, name_len, data_ptr, floats]`. Edits are
//!   written back to `data_ptr`.
//! - `has(name) -> 0 | 1`.
//! - `out_ptr()`, `out_len()`: the JSON result, or the error text.
//!
//! Status: 0 ok, 1 thrown, 2 out of memory, 3 missing export.
//! Imports: `env.tessera_log(ptr, len)`, the shim's clock, and host calls:
//! `env.tessera_host(name, args_json) -> len` runs a host function, then
//! `env.tessera_reply(ptr)` copies its `{"ok": ..}` or `{"error": ..}` reply.

use rquickjs::function::Rest;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::{
    ArrayBuffer, CatchResultExt, Coerced, Context, Ctx, Exception, Function, Module, Object,
    Persistent, Runtime, TypedArray, Value,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::slice;
use std::sync::{Arc, Mutex};
use swc_common::comments::SingleThreadedComments;
use swc_common::errors::{EmitterWriter, HANDLER, Handler};
use swc_common::sync::Lrc;
use swc_common::{FileName, GLOBALS, Globals, Mark, SourceMap};
use swc_ecma_ast::{EsVersion, Program};
use swc_ecma_codegen::{Config as CodegenConfig, Emitter, text_writer::JsWriter};
use swc_ecma_parser::{EsSyntax, Parser, StringInput, Syntax, TsSyntax, lexer::Lexer};
use swc_ecma_transforms_base::fixer::fixer;
use swc_ecma_transforms_base::helpers::{HELPERS, Helpers, inject_helpers};
use swc_ecma_transforms_base::hygiene::hygiene;
use swc_ecma_transforms_base::resolver;
use swc_ecma_transforms_react::{Options as JsxOptions, Runtime as JsxRuntime, jsx};
use swc_ecma_transforms_typescript::typescript;
use swc_ts_fast_strip::{Mode, Options, operate};

#[link(wasm_import_module = "env")]
unsafe extern "C" {
    fn tessera_log(ptr: *const u8, len: usize);
    fn tessera_host(np: *const u8, nl: usize, ap: *const u8, al: usize) -> u32;
    fn tessera_reply(ptr: *mut u8);
}

/// Runs host function `name` with JSON `args`. Returns the reply JSON.
fn host_call(name: &str, args: &str) -> String {
    // SAFETY: the host reads both strings during the call.
    let len = unsafe { tessera_host(name.as_ptr(), name.len(), args.as_ptr(), args.len()) };
    let mut reply = vec![0u8; len as usize];
    // SAFETY: the host writes `len` bytes, the size of `reply`.
    unsafe { tessera_reply(reply.as_mut_ptr()) };
    String::from_utf8_lossy(&reply).into_owned()
}

/// Fields drop in order, so the runtime goes last.
struct State {
    context: Context,
    exports: Persistent<Object<'static>>,
    _runtime: Runtime,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// The last call's arrays, alive until the host has read them.
    static HELD: RefCell<Vec<Persistent<Object<'static>>>> = const { RefCell::new(Vec::new()) };
    static MODULES: RefCell<BTreeMap<String, String>> = const { RefCell::new(BTreeMap::new()) };
}

fn text(ptr: u32, len: u32) -> String {
    // SAFETY: the host wrote `len` bytes at `ptr` in this memory.
    let bytes = unsafe { slice::from_raw_parts(ptr as *const u8, len as usize) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// The JS `host(name, args)`: the `ok` value, or a throw with the error.
fn host<'js>(ctx: Ctx<'js>, name: String, args: Value<'js>) -> rquickjs::Result<Value<'js>> {
    let args = ctx.json_stringify(args)?;
    let args = args.map_or(Ok("null".into()), |t| t.to_string())?;
    let reply: Object = ctx.json_parse(host_call(&name, &args))?.get()?;
    if let Some(error) = reply.get::<_, Option<String>>("error")? {
        return Err(Exception::throw_message(&ctx, &error));
    }
    reply.get("ok")
}

fn set_out(s: &str) {
    OUT.with(|o| {
        let mut o = o.borrow_mut();
        o.clear();
        o.extend_from_slice(s.as_bytes());
    });
}

fn failed(message: &str) -> u32 {
    set_out(message);
    if message.contains("out of memory") {
        2
    } else {
        1
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn buf_alloc(len: u32) -> u32 {
    let mut v = Vec::<u8>::with_capacity(len as usize);
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p as u32
}

/// # Safety
/// `ptr` and `len` must come from one `buf_alloc` call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn buf_free(ptr: u32, len: u32) {
    drop(unsafe { Vec::from_raw_parts(ptr as *mut u8, 0, len as usize) });
}

#[unsafe(no_mangle)]
pub extern "C" fn out_ptr() -> u32 {
    OUT.with(|o| o.borrow().as_ptr() as u32)
}

#[unsafe(no_mangle)]
pub extern "C" fn out_len() -> u32 {
    OUT.with(|o| o.borrow().len() as u32)
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum Lang {
    Js,
    Ts,
    Tsx,
    Jsx,
}

fn lang_of(name: &str) -> Lang {
    let ext = Path::new(name).extension().and_then(|e| e.to_str());
    match ext {
        Some(e) if e.eq_ignore_ascii_case("ts") || e.eq_ignore_ascii_case("mts") => Lang::Ts,
        Some(e) if e.eq_ignore_ascii_case("tsx") => Lang::Tsx,
        Some(e) if e.eq_ignore_ascii_case("jsx") => Lang::Jsx,
        _ => Lang::Js,
    }
}

fn capture_error(buf: &Capture, fallback: impl std::fmt::Display) -> String {
    let detail = String::from_utf8_lossy(&buf.0.lock().unwrap())
        .trim()
        .to_string();
    if detail.is_empty() {
        fallback.to_string()
    } else {
        detail
    }
}

fn strip_ts(name: &str, source: &str) -> Result<String, String> {
    let cm: Lrc<SourceMap> = Default::default();
    let buf = Capture::default();
    let emitter = EmitterWriter::new(Box::new(buf.clone()), Some(cm.clone()), false, false);
    let handler = Handler::with_emitter(true, false, Box::new(emitter));
    let options = Options {
        module: Some(true),
        filename: Some(name.into()),
        mode: Mode::StripOnly,
        ..Default::default()
    };
    let out = GLOBALS.set(&Globals::new(), || {
        operate(&cm, &handler, source.into(), options)
    });
    match out {
        Ok(out) => Ok(out.code),
        Err(err) => Err(capture_error(&buf, err)),
    }
}

fn compile_jsx(name: &str, source: &str, ts: bool) -> Result<String, String> {
    let cm: Lrc<SourceMap> = Default::default();
    let buf = Capture::default();
    let emitter = EmitterWriter::new(Box::new(buf.clone()), Some(cm.clone()), false, false);
    let handler = Handler::with_emitter(true, false, Box::new(emitter));
    let fm = cm.new_source_file(FileName::Real(name.into()).into(), source.to_owned());
    let comments = SingleThreadedComments::default();
    let syntax = if ts {
        Syntax::Typescript(TsSyntax {
            tsx: true,
            decorators: true,
            ..Default::default()
        })
    } else {
        Syntax::Es(EsSyntax {
            jsx: true,
            ..Default::default()
        })
    };
    let lexer = Lexer::new(
        syntax,
        EsVersion::latest(),
        StringInput::from(&*fm),
        Some(&comments),
    );
    let mut parser = Parser::new_from(lexer);
    let parsed = parser.parse_module();
    let errors = parser.take_errors();
    let mut program = match parsed {
        Ok(module) if errors.is_empty() => Program::Module(module),
        Ok(_) => {
            for e in errors {
                e.into_diagnostic(&handler).emit();
            }
            return Err(capture_error(&buf, "Syntax error"));
        }
        Err(err) => {
            err.into_diagnostic(&handler).emit();
            for e in errors {
                e.into_diagnostic(&handler).emit();
            }
            return Err(capture_error(&buf, "Syntax error"));
        }
    };
    GLOBALS.set(&Globals::new(), || {
        HANDLER.set(&handler, || {
            let unresolved = Mark::new();
            let top_level = Mark::new();
            HELPERS.set(&Helpers::new(false), || {
                program.mutate(&mut resolver(unresolved, top_level, ts));
                if ts {
                    program.mutate(&mut typescript::typescript(
                        Default::default(),
                        unresolved,
                        top_level,
                    ));
                }
                program.mutate(&mut jsx(
                    cm.clone(),
                    Some(comments.clone()),
                    JsxOptions {
                        next: Some(true),
                        runtime: Some(JsxRuntime::Classic),
                        pragma: Some("h".into()),
                        pragma_frag: Some("Fragment".into()),
                        development: Some(false),
                        refresh: None,
                        ..Default::default()
                    },
                    top_level,
                    unresolved,
                ));
                program.mutate(&mut inject_helpers(unresolved));
                program.mutate(&mut hygiene());
                program.mutate(&mut fixer(Some(&comments)));
            });
            if handler.has_errors() {
                return Err(capture_error(&buf, "JSX transform error"));
            }
            let mut bytes = Vec::with_capacity(source.len());
            let mut emitter = Emitter {
                cfg: CodegenConfig::default(),
                comments: None,
                cm: cm.clone(),
                wr: JsWriter::new(cm.clone(), "\n", &mut bytes, None),
            };
            emitter
                .emit_program(&program)
                .map_err(|e| format!("codegen: {e}"))?;
            String::from_utf8(bytes).map_err(|e| format!("utf8: {e}"))
        })
    })
}

fn prepare_source(name: &str, source: &str) -> Result<String, String> {
    match lang_of(name) {
        Lang::Js => Ok(source.to_owned()),
        Lang::Ts => strip_ts(name, source),
        Lang::Tsx => compile_jsx(name, source, true),
        Lang::Jsx => compile_jsx(name, source, false),
    }
}

fn normalize_path(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn resolve_spec(base: &str, spec: &str) -> Option<String> {
    if spec.starts_with("./") || spec.starts_with("../") {
        let dir = base.rsplit_once('/').map_or("", |(d, _)| d);
        if dir.is_empty() {
            normalize_path(spec)
        } else {
            normalize_path(&format!("{dir}/{spec}"))
        }
    } else {
        normalize_path(spec)
    }
}

fn lookup_module(candidate: &str) -> Option<String> {
    MODULES.with(|m| {
        let map = m.borrow();
        if map.contains_key(candidate) {
            return Some(candidate.to_owned());
        }
        for ext in [".js", ".ts", ".mjs", ".mts", ".jsx", ".tsx"] {
            let with_ext = format!("{candidate}{ext}");
            if map.contains_key(&with_ext) {
                return Some(with_ext);
            }
        }
        None
    })
}

struct MapResolver;

impl Resolver for MapResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        resolve_spec(base, name)
            .and_then(|cand| lookup_module(&cand))
            .ok_or_else(|| rquickjs::Error::new_resolving(base, name))
    }
}

struct MapLoader;

impl Loader for MapLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let raw = MODULES
            .with(|m| m.borrow().get(name).cloned())
            .ok_or_else(|| rquickjs::Error::new_loading(name))?;
        let prepared =
            prepare_source(name, &raw).map_err(|err| Exception::throw_message(ctx, &err))?;
        Module::declare(ctx.clone(), name, prepared)
    }
}

fn open(name: &str, source: &str, limit: u32) -> Result<State, String> {
    let source = prepare_source(name, source)?;
    let runtime = Runtime::new().map_err(|e| e.to_string())?;
    runtime.set_memory_limit(limit as usize);
    // The frame address reads 0 in wasm, so QuickJS's own check misfires.
    // The stack sits first in memory: an overflow traps out of bounds.
    runtime.set_max_stack_size(0);
    runtime.set_loader(MapResolver, MapLoader);
    let context = Context::full(&runtime).map_err(|e| e.to_string())?;
    let exports = context.with(|ctx| {
        let made = (|| {
            let log = Function::new(ctx.clone(), |words: Rest<Coerced<String>>| {
                let words: Vec<String> = words.0.into_iter().map(|w| w.0).collect();
                let line = words.join(" ");
                // SAFETY: the host reads `len` bytes at `ptr` during the call.
                unsafe { tessera_log(line.as_ptr(), line.len()) }
            })?;
            ctx.globals().set("log", log)?;
            let host = Function::new(ctx.clone(), host)?;
            ctx.globals().set("host", host)?;
            let (module, done) = Module::declare(ctx.clone(), name, source)?.eval()?;
            done.finish::<()>()?;
            Ok(Persistent::save(&ctx, module.namespace()?))
        })();
        made.catch(&ctx).map_err(|e| e.to_string())
    })?;
    Ok(State {
        context,
        exports,
        _runtime: runtime,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn register_module(np: u32, nl: u32, sp: u32, sl: u32) -> u32 {
    let raw_name = text(np, nl);
    let Some(name) = normalize_path(&raw_name) else {
        return failed("invalid module name");
    };
    let source = text(sp, sl);
    MODULES.with(|m| {
        m.borrow_mut().insert(name, source);
    });
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn clear_modules() {
    MODULES.with(|m| m.borrow_mut().clear());
}

#[unsafe(no_mangle)]
pub extern "C" fn load(np: u32, nl: u32, sp: u32, sl: u32, limit: u32) -> u32 {
    HELD.with(|h| h.borrow_mut().clear());
    STATE.with(|s| s.borrow_mut().take());
    match open(&text(np, nl), &text(sp, sl), limit) {
        Ok(state) => {
            STATE.with(|s| *s.borrow_mut() = Some(state));
            0
        }
        Err(e) => failed(&e),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn call(fp: u32, fl: u32, cp: u32, cl: u32, dp: u32, n: u32) -> u32 {
    HELD.with(|h| h.borrow_mut().clear());
    let (function, context) = (text(fp, fl), text(cp, cl));
    // SAFETY: the host wrote `n` descriptors at `dp`.
    let desc = unsafe { slice::from_raw_parts_mut(dp as *mut [u32; 4], n as usize) };
    STATE.with(|s| {
        let s = s.borrow();
        let Some(state) = s.as_ref() else {
            return failed("no script is loaded");
        };
        let exports = state.exports.clone();
        let done = state.context.with(|ctx| {
            let ran = (|| -> rquickjs::Result<Option<String>> {
                let Ok(f) = exports.restore(&ctx)?.get::<_, Function>(function.as_str()) else {
                    return Ok(None);
                };
                let arg: Object = ctx.json_parse(context.as_str())?.get()?;
                let mut views = Vec::new();
                for d in desc.iter() {
                    let bytes = d[3] as usize * 4;
                    // SAFETY: the host got `d[2]` from `buf_alloc(bytes)` and gives it up here.
                    let data = unsafe { Vec::from_raw_parts(d[2] as *mut u8, bytes, bytes) };
                    let buffer = ArrayBuffer::from_source(ctx.clone(), data)?;
                    let view = TypedArray::<f32>::from_arraybuffer(buffer)?;
                    arg.set(text(d[0], d[1]), view.clone())?;
                    views.push(view);
                }
                let back: Value = f.call((arg,))?;
                // The host reads each array where it now lives.
                for (d, view) in desc.iter_mut().zip(&views) {
                    let raw = view.as_raw().filter(|r| r.len() == d[3] as usize * 4);
                    let raw = raw.ok_or_else(|| {
                        Exception::throw_type(&ctx, "the script detached an array")
                    })?;
                    d[2] = raw.as_ptr() as *mut u8 as u32;
                }
                HELD.with(|h| {
                    h.borrow_mut().extend(
                        views
                            .into_iter()
                            .map(|v| Persistent::save(&ctx, v.into_object())),
                    )
                });
                let json = ctx.json_stringify(back)?;
                Ok(Some(json.map_or(Ok("null".into()), |t| t.to_string())?))
            })();
            ran.catch(&ctx).map_err(|e| e.to_string())
        });
        match done {
            Ok(Some(json)) => {
                set_out(&json);
                0
            }
            Ok(None) => {
                set_out(&function);
                3
            }
            Err(e) => failed(&e),
        }
    })
}

/// 1 if the loaded module exports a function called `name`.
#[unsafe(no_mangle)]
pub extern "C" fn has(np: u32, nl: u32) -> u32 {
    let name = text(np, nl);
    STATE.with(|s| {
        let s = s.borrow();
        let Some(state) = s.as_ref() else { return 0 };
        let exports = state.exports.clone();
        state.context.with(|ctx| {
            let f = exports
                .restore(&ctx)
                .and_then(|e| e.get::<_, Function>(name.as_str()));
            u32::from(f.is_ok())
        })
    })
}
