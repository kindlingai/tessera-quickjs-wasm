//! End-to-end verification tests for the built `tessera-quickjs-wasm` crate.

#[cfg(test)]
mod tests {
    use flate2::read::GzDecoder;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use wasmi::{
        Caller, Config, Engine, Instance, Linker, Memory, Module, Store, StoreLimits,
        StoreLimitsBuilder,
    };

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(64);
        for b in Sha256::digest(bytes) {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    fn gunzip_wasm() -> Vec<u8> {
        let mut out = Vec::with_capacity(tessera_quickjs_wasm::WASM_LEN);
        GzDecoder::new(tessera_quickjs_wasm::WASM_GZ)
            .read_to_end(&mut out)
            .expect("valid gzip stream");
        out
    }

    struct HostData {
        limits: StoreLimits,
        reply: Vec<u8>,
        logs: Vec<String>,
    }

    fn text(memory: &Memory, store: &Store<HostData>, ptr: u32, len: u32) -> String {
        let start = ptr as usize;
        let end = start + len as usize;
        String::from_utf8_lossy(&memory.data(store)[start..end]).into_owned()
    }

    fn start_vm(
        wasm: &[u8],
        memory_bytes: usize,
        fuel: u64,
    ) -> (Store<HostData>, Instance, Memory) {
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, wasm).expect("valid wasm module");
        let data = HostData {
            limits: StoreLimitsBuilder::new().memory_size(memory_bytes).build(),
            reply: Vec::new(),
            logs: Vec::new(),
        };
        let mut store = Store::new(&engine, data);
        store.limiter(|d| &mut d.limits);
        store.set_fuel(fuel).unwrap();

        let mut linker = Linker::new(&engine);
        linker
            .func_wrap(
                "env",
                "tessera_log",
                |mut c: Caller<'_, HostData>, p: u32, l: u32| {
                    let mem = c.get_export("memory").unwrap().into_memory().unwrap();
                    let bytes = &mem.data(&c)[p as usize..(p + l) as usize];
                    let line = String::from_utf8_lossy(bytes).into_owned();
                    c.data_mut().logs.push(line);
                },
            )
            .unwrap();
        linker
            .func_wrap(
                "env",
                "tessera_host",
                |mut c: Caller<'_, HostData>, np: u32, nl: u32, ap: u32, al: u32| -> u32 {
                    let mem = c.get_export("memory").unwrap().into_memory().unwrap();
                    let name =
                        String::from_utf8_lossy(&mem.data(&c)[np as usize..(np + nl) as usize])
                            .into_owned();
                    let args =
                        String::from_utf8_lossy(&mem.data(&c)[ap as usize..(ap + al) as usize])
                            .into_owned();
                    let val: Value = serde_json::from_str(&args).unwrap_or(Value::Null);
                    let out = match name.as_str() {
                        "add" => json!({ "ok": val["x"].as_f64().unwrap_or_default() + 1.0 }),
                        _ => json!({ "error": format!("no {name}") }),
                    };
                    let bytes = out.to_string().into_bytes();
                    let len = bytes.len() as u32;
                    c.data_mut().reply = bytes;
                    len
                },
            )
            .unwrap();
        linker
            .func_wrap(
                "env",
                "tessera_reply",
                |mut c: Caller<'_, HostData>, ptr: u32| {
                    let mem = c.get_export("memory").unwrap().into_memory().unwrap();
                    let reply = std::mem::take(&mut c.data_mut().reply);
                    mem.data_mut(&mut c)[ptr as usize..ptr as usize + reply.len()]
                        .copy_from_slice(&reply);
                },
            )
            .unwrap();
        linker
            .func_wrap("env", "__rquickjs_host_now_us", || -> f64 { 0.0 })
            .unwrap();

        let instance = linker
            .instantiate_and_start(&mut store, &module)
            .expect("instantiate");
        let memory = instance
            .get_memory(&store, "memory")
            .expect("memory export");
        (store, instance, memory)
    }

    fn alloc_bytes(
        store: &mut Store<HostData>,
        inst: &Instance,
        mem: &Memory,
        bytes: &[u8],
    ) -> (u32, u32) {
        let alloc = inst
            .get_typed_func::<u32, u32>(&*store, "buf_alloc")
            .unwrap();
        let ptr = alloc.call(&mut *store, bytes.len() as u32).unwrap();
        mem.data_mut(&mut *store)[ptr as usize..ptr as usize + bytes.len()].copy_from_slice(bytes);
        (ptr, bytes.len() as u32)
    }

    fn read_out(store: &mut Store<HostData>, inst: &Instance, mem: &Memory) -> String {
        let ptr = inst
            .get_typed_func::<(), u32>(&*store, "out_ptr")
            .unwrap()
            .call(&mut *store, ())
            .unwrap();
        let len = inst
            .get_typed_func::<(), u32>(&*store, "out_len")
            .unwrap()
            .call(&mut *store, ())
            .unwrap();
        text(mem, store, ptr, len)
    }

    #[test]
    fn metadata_and_hashes_match_blob() {
        let gz = tessera_quickjs_wasm::WASM_GZ;
        assert_eq!(gz.len(), tessera_quickjs_wasm::WASM_GZ_LEN);
        assert_eq!(sha256_hex(gz), tessera_quickjs_wasm::WASM_GZ_SHA256);

        let wasm = gunzip_wasm();
        assert_eq!(wasm.len(), tessera_quickjs_wasm::WASM_LEN);
        assert_eq!(sha256_hex(&wasm), tessera_quickjs_wasm::WASM_SHA256);
        assert_eq!(&wasm[..4], b"\0asm");

        let prov: Value = serde_json::from_str(tessera_quickjs_wasm::PROVENANCE_JSON)
            .expect("valid provenance json");
        assert_eq!(
            prov["wasm_sha256"].as_str(),
            Some(tessera_quickjs_wasm::WASM_SHA256)
        );
        assert_eq!(
            prov["wasm_gz_sha256"].as_str(),
            Some(tessera_quickjs_wasm::WASM_GZ_SHA256)
        );
        assert_eq!(
            prov["rquickjs_rev"].as_str(),
            Some(tessera_quickjs_wasm::RQUICKJS_REV)
        );
        assert_eq!(
            prov["quickjs_rev"].as_str(),
            Some(tessera_quickjs_wasm::QUICKJS_REV)
        );
        assert_eq!(
            prov["swc_ts_fast_strip_version"].as_str(),
            Some(tessera_quickjs_wasm::SWC_TS_FAST_STRIP_VERSION)
        );
        assert_eq!(tessera_quickjs_wasm::ABI_VERSION, 1);
    }

    #[test]
    fn guest_executes_js_arrays_host_and_limits() {
        let wasm = gunzip_wasm();
        let (mut store, inst, mem) = start_vm(&wasm, 64 << 20, 1 << 30);

        let src = r#"
let n = 0;
export function step(s) {
    n += 1;
    log("step", n);
    s.x[0] *= 2;
    const added = host("add", { x: s.x[0] });
    return { n, added };
}
export function spin() { for (;;) {} }
"#;
        let (np, nl) = alloc_bytes(&mut store, &inst, &mem, b"test.js");
        let (sp, sl) = alloc_bytes(&mut store, &inst, &mem, src.as_bytes());
        let load = inst
            .get_typed_func::<(u32, u32, u32, u32, u32), u32>(&store, "load")
            .unwrap();
        assert_eq!(
            load.call(&mut store, (np, nl, sp, sl, 32 << 20)).unwrap(),
            0
        );

        let has = inst
            .get_typed_func::<(u32, u32), u32>(&store, "has")
            .unwrap();
        let (fn_p, fn_l) = alloc_bytes(&mut store, &inst, &mem, b"step");
        assert_eq!(has.call(&mut store, (fn_p, fn_l)).unwrap(), 1);
        let (miss_p, miss_l) = alloc_bytes(&mut store, &inst, &mem, b"missing");
        assert_eq!(has.call(&mut store, (miss_p, miss_l)).unwrap(), 0);

        // Call `step` with Float32Array `x = [1.5]`.
        let (ctx_p, ctx_l) = alloc_bytes(&mut store, &inst, &mem, b"{}");
        let (arr_np, arr_nl) = alloc_bytes(&mut store, &inst, &mem, b"x");
        let (arr_p, _) = alloc_bytes(&mut store, &inst, &mem, &1.5f32.to_le_bytes());
        let desc: [u32; 4] = [arr_np, arr_nl, arr_p, 1];
        let desc_bytes: Vec<u8> = desc.iter().flat_map(|v| v.to_le_bytes()).collect();
        let (dp, _) = alloc_bytes(&mut store, &inst, &mem, &desc_bytes);
        let call = inst
            .get_typed_func::<(u32, u32, u32, u32, u32, u32), u32>(&store, "call")
            .unwrap();
        let status = call
            .call(&mut store, (fn_p, fn_l, ctx_p, ctx_l, dp, 1))
            .unwrap();
        assert_eq!(status, 0, "out={}", read_out(&mut store, &inst, &mem));

        let out: Value = serde_json::from_str(&read_out(&mut store, &inst, &mem)).unwrap();
        assert_eq!(out, json!({ "n": 1, "added": 4 }));
        let ptr_field = &mem.data(&store)[dp as usize + 8..dp as usize + 12];
        let new_arr_p = u32::from_le_bytes(ptr_field.try_into().unwrap()) as usize;
        let x0 = f32::from_le_bytes(
            mem.data(&store)[new_arr_p..new_arr_p + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(x0, 3.0);
        assert_eq!(store.data().logs, vec!["step 1"]);

        // Fuel exhaustion traps cleanly.
        store.set_fuel(1_000_000).unwrap();
        let (spin_p, spin_l) = alloc_bytes(&mut store, &inst, &mem, b"spin");
        let trapped = call.call(&mut store, (spin_p, spin_l, ctx_p, ctx_l, 0, 0));
        assert!(trapped.is_err(), "spin must trap on fuel");
    }

    #[test]
    fn guest_strips_typescript() {
        let wasm = gunzip_wasm();
        let (mut store, inst, mem) = start_vm(&wasm, 64 << 20, 1 << 30);

        let src = "interface Input { at: number; }
type Out = { n: number };
let n: number = 0;
export function step(s: Input): Out {
  n += 1 as number;
  if (s.at > 1) throw new Error('boom');
  return { n } satisfies Out;
}";
        let (np, nl) = alloc_bytes(&mut store, &inst, &mem, b"driver.ts");
        let (sp, sl) = alloc_bytes(&mut store, &inst, &mem, src.as_bytes());
        let load = inst
            .get_typed_func::<(u32, u32, u32, u32, u32), u32>(&store, "load")
            .unwrap();
        let status = load.call(&mut store, (np, nl, sp, sl, 32 << 20)).unwrap();
        assert_eq!(
            status,
            0,
            "load failed: {}",
            read_out(&mut store, &inst, &mem)
        );

        let call = inst
            .get_typed_func::<(u32, u32, u32, u32, u32, u32), u32>(&store, "call")
            .unwrap();
        let (fn_p, fn_l) = alloc_bytes(&mut store, &inst, &mem, b"step");
        let (ctx_p, ctx_l) = alloc_bytes(&mut store, &inst, &mem, br#"{"at":1}"#);
        let status = call
            .call(&mut store, (fn_p, fn_l, ctx_p, ctx_l, 0, 0))
            .unwrap();
        assert_eq!(status, 0, "out={}", read_out(&mut store, &inst, &mem));
        let out: Value = serde_json::from_str(&read_out(&mut store, &inst, &mem)).unwrap();
        assert_eq!(out, json!({ "n": 1 }));

        let (ctx2_p, ctx2_l) = alloc_bytes(&mut store, &inst, &mem, br#"{"at":2}"#);
        let status = call
            .call(&mut store, (fn_p, fn_l, ctx2_p, ctx2_l, 0, 0))
            .unwrap();
        assert_eq!(status, 1);
        let err = read_out(&mut store, &inst, &mem);
        assert!(
            err.contains("boom") && err.contains("driver.ts:6"),
            "err={err}"
        );

        let (bp, bl) = alloc_bytes(&mut store, &inst, &mem, b"bad.ts");
        let (bs_p, bs_l) = alloc_bytes(&mut store, &inst, &mem, b"export enum E { A = 1 }");
        let status = load
            .call(&mut store, (bp, bl, bs_p, bs_l, 32 << 20))
            .unwrap();
        assert_eq!(status, 1);
        let err = read_out(&mut store, &inst, &mem);
        assert!(err.contains("enum"), "err={err}");
    }

    #[test]
    fn guest_compiles_tsx() {
        let wasm = gunzip_wasm();
        let (mut store, inst, mem) = start_vm(&wasm, 64 << 20, 1 << 30);

        let src = r#"
interface Props { name: string; ok: boolean; }
function Fragment(props: { children?: unknown[] }) {
  return { tag: "fragment", children: props.children ?? [] };
}
function h(tag: unknown, props: Record<string, unknown> | null, ...children: unknown[]): unknown {
  if (typeof tag === "function") return tag({ ...(props ?? {}), children });
  return { tag, props: props ?? {}, children: children.filter((c) => c !== false && c != null) };
}
function Banner({ name, ok }: Props) {
  return (
    <box gap={1}>
      <>
        <label>{name}</label>
        {ok && <badge>ready</badge>}
      </>
    </box>
  );
}
export function view(props: Props) {
  return <Banner name={props.name} ok={props.ok} />;
}
"#;
        let (np, nl) = alloc_bytes(&mut store, &inst, &mem, b"view.tsx");
        let (sp, sl) = alloc_bytes(&mut store, &inst, &mem, src.as_bytes());
        let load = inst
            .get_typed_func::<(u32, u32, u32, u32, u32), u32>(&store, "load")
            .unwrap();
        let status = load.call(&mut store, (np, nl, sp, sl, 32 << 20)).unwrap();
        assert_eq!(
            status,
            0,
            "load failed: {}",
            read_out(&mut store, &inst, &mem)
        );

        let call = inst
            .get_typed_func::<(u32, u32, u32, u32, u32, u32), u32>(&store, "call")
            .unwrap();
        let (fn_p, fn_l) = alloc_bytes(&mut store, &inst, &mem, b"view");
        let (ctx_p, ctx_l) =
            alloc_bytes(&mut store, &inst, &mem, br#"{"name":"tessera","ok":true}"#);
        let status = call
            .call(&mut store, (fn_p, fn_l, ctx_p, ctx_l, 0, 0))
            .unwrap();
        assert_eq!(status, 0, "out={}", read_out(&mut store, &inst, &mem));
        let out: Value = serde_json::from_str(&read_out(&mut store, &inst, &mem)).unwrap();
        assert_eq!(
            out,
            json!({
                "tag": "box",
                "props": { "gap": 1 },
                "children": [
                    {
                        "tag": "fragment",
                        "children": [
                            { "tag": "label", "props": {}, "children": ["tessera"] },
                            { "tag": "badge", "props": {}, "children": ["ready"] }
                        ]
                    }
                ]
            })
        );
    }

    #[test]
    fn guest_loads_registered_modules() {
        let wasm = gunzip_wasm();
        let (mut store, inst, mem) = start_vm(&wasm, 64 << 20, 1 << 30);

        let reg = inst
            .get_typed_func::<(u32, u32, u32, u32), u32>(&store, "register_module")
            .unwrap();
        let clear = inst
            .get_typed_func::<(), ()>(&store, "clear_modules")
            .unwrap();
        let load = inst
            .get_typed_func::<(u32, u32, u32, u32, u32), u32>(&store, "load")
            .unwrap();
        let call = inst
            .get_typed_func::<(u32, u32, u32, u32, u32, u32), u32>(&store, "call")
            .unwrap();

        let register = |store: &mut Store<HostData>, name: &str, src: &str| {
            let (np, nl) = alloc_bytes(store, &inst, &mem, name.as_bytes());
            let (sp, sl) = alloc_bytes(store, &inst, &mem, src.as_bytes());
            assert_eq!(reg.call(store, (np, nl, sp, sl)).unwrap(), 0);
        };

        register(
            &mut store,
            "tessera/math",
            "export function add(a, b) { return a + b; }",
        );
        register(
            &mut store,
            "shared/scale.ts",
            "import { add } from 'tessera/math';
export function bump(x: number): number { return add(x, 2) * 3; }",
        );

        let entry = r#"
import { bump } from "../shared/scale";
export function run(s) { return { out: bump(s.x) }; }
"#;
        let (np, nl) = alloc_bytes(&mut store, &inst, &mem, b"app/main.js");
        let (sp, sl) = alloc_bytes(&mut store, &inst, &mem, entry.as_bytes());
        assert_eq!(
            load.call(&mut store, (np, nl, sp, sl, 32 << 20)).unwrap(),
            0,
            "load failed: {}",
            read_out(&mut store, &inst, &mem)
        );

        let (fp, fl) = alloc_bytes(&mut store, &inst, &mem, b"run");
        let (cp, cl) = alloc_bytes(&mut store, &inst, &mem, br#"{"x":4}"#);
        assert_eq!(call.call(&mut store, (fp, fl, cp, cl, 0, 0)).unwrap(), 0);
        let out: Value = serde_json::from_str(&read_out(&mut store, &inst, &mem)).unwrap();
        assert_eq!(out, json!({ "out": 18 }));

        clear.call(&mut store, ()).unwrap();
        let (np2, nl2) = alloc_bytes(&mut store, &inst, &mem, b"app/main.js");
        let (sp2, sl2) = alloc_bytes(&mut store, &inst, &mem, entry.as_bytes());
        assert_eq!(
            load.call(&mut store, (np2, nl2, sp2, sl2, 32 << 20))
                .unwrap(),
            1
        );
    }
}
