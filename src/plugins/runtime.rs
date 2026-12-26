//! Runs a plugin: one WebAssembly module, interpreted, that sees only what it is given here.
//!
//! Version 1 of the interface. The module exports
//! - `memory`,
//! - `jelly_abi_1`, of any kind, so that a module for another version is refused,
//! - `alloc(length: u32) -> u32`, which returns the address of a new buffer,
//! - `analyze(address: u32, length: u32) -> u64`, which reads a JSON object and returns JSON, its
//!   address in the high half and its length in the low half.
//!
//! The object holds the plugin's `configuration` and the `items` of one season or one movie. The
//! module may import `jelly.fingerprint(item: u32, address: u32)`, which writes the `frames` points
//! of an item as little-endian `u32`.

use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;
use serde_json::Value;
use wasmi::{Caller, Config, Engine, Linker, Module, Store, StoreLimits, StoreLimitsBuilder};

const MEMORY_LIMIT: usize = 64 << 20;
const OUTPUT_LIMIT: usize = 1 << 20;
/// Comparing two unrelated 50-minute episodes takes 3e10 with the default settings and about 6e11 with
/// the widest ones. A plugin that never returns stops after some 20 seconds per item on a desktop CPU.
const FUEL_PER_ITEM: u64 = 1_000_000_000_000;

struct Host {
    limits: StoreLimits,
    fingerprints: Vec<Vec<u32>>,
}

fn fingerprint(mut caller: Caller<'_, Host>, item: u32, address: u32) -> Result<(), wasmi::Error> {
    let memory = caller
        .get_export("memory")
        .and_then(wasmi::Extern::into_memory)
        .ok_or_else(|| wasmi::Error::new("the plugin exports no memory"))?;
    let fuel = caller.get_fuel()?;
    let (memory, host) = memory.data_and_store_mut(&mut caller);
    let points = host
        .fingerprints
        .get(item as usize)
        .ok_or_else(|| wasmi::Error::new("the plugin asked for an unknown item"))?;
    let target = memory
        .get_mut(address as usize..)
        .and_then(|memory| memory.get_mut(..points.len() * 4))
        .ok_or_else(|| wasmi::Error::new("the plugin has no room for a fingerprint"))?;
    for (bytes, point) in target.as_chunks_mut().0.iter_mut().zip(points) {
        *bytes = point.to_le_bytes();
    }
    // Only instructions use fuel, so a loop of copies would run far longer than one without.
    let cost = target.len() as u64;
    caller.set_fuel(fuel.saturating_sub(cost))
}

fn call(wasm: &[u8], input: &[u8], fingerprints: Vec<Vec<u32>>, fuel: u64) -> Result<Vec<u8>> {
    let engine = Engine::new(Config::default().consume_fuel(true));
    let module = Module::new(&engine, wasm)?;
    ensure!(
        module.get_export("jelly_abi_1").is_some(),
        "the plugin is not made for version 1 of the plugin interface"
    );
    let limits = StoreLimitsBuilder::new()
        .memory_size(MEMORY_LIMIT)
        .memories(1)
        .table_elements(10_000)
        .tables(1)
        .trap_on_grow_failure(true)
        .build();
    let mut store = Store::new(
        &engine,
        Host {
            limits,
            fingerprints,
        },
    );
    store.limiter(|host| &mut host.limits);
    store.set_fuel(fuel)?;
    let mut linker = Linker::new(&engine);
    linker.func_wrap("jelly", "fingerprint", fingerprint)?;
    let instance = linker.instantiate_and_start(&mut store, &module)?;
    let memory = instance
        .get_memory(&store, "memory")
        .context("the plugin exports no memory")?;
    let alloc = instance.get_typed_func::<u32, u32>(&store, "alloc")?;
    let analyze = instance.get_typed_func::<(u32, u32), u64>(&store, "analyze")?;

    let length = u32::try_from(input.len())?;
    let address = alloc.call(&mut store, length)?;
    memory
        .write(&mut store, address as usize, input)
        .context("the plugin returned a bad buffer")?;
    let output = analyze.call(&mut store, (address, length))?;
    let (address, length) = ((output >> 32) as usize, output as u32 as usize);
    ensure!(length <= OUTPUT_LIMIT, "the plugin returned too much");
    let output = memory
        .data(&store)
        .get(address..)
        .and_then(|memory| memory.get(..length))
        .context("the plugin returned a bad address")?;
    Ok(output.to_vec())
}

/// Loads the plugin, calls `analyze` once and unloads it, so an idle server spends no memory on it.
/// `fingerprints` has one entry for each of the input's items.
pub async fn analyze<T: DeserializeOwned>(
    wasm: &'static [u8],
    input: Value,
    fingerprints: Vec<Vec<u32>>,
) -> Result<T> {
    let output = tokio::task::spawn_blocking(move || {
        let fuel = FUEL_PER_ITEM * fingerprints.len() as u64;
        call(wasm, input.to_string().as_bytes(), fingerprints, fuel)
    })
    .await??;
    serde_json::from_slice(&output).context("the plugin returned invalid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error of a module that has the given parts, `memory` and `jelly_abi_1`.
    fn error(alloc: &str, analyze: &str, rest: &str) -> String {
        let module = format!(
            "(module {rest} (memory (export \"memory\") 1) (global (export \"jelly_abi_1\") i32 (i32.const 0))
               (func (export \"alloc\") (param i32) (result i32) {alloc})
               (func (export \"analyze\") (param i32 i32) (result i64) {analyze}))"
        );
        failure(&module)
    }

    fn failure(module: &str) -> String {
        let wasm = wat::parse_str(module).unwrap();
        let error = call(&wasm, b"{}", vec![vec![7; 3]], 1_000_000).unwrap_err();
        format!("{error:#}")
    }

    #[test]
    fn a_plugin_gets_its_input_and_the_fingerprints() {
        let wasm = wat::parse_str(
            "(module (import \"jelly\" \"fingerprint\" (func $fingerprint (param i32 i32)))
               (memory (export \"memory\") 1) (func (export \"jelly_abi_1\"))
               (func (export \"alloc\") (param i32) (result i32) (i32.const 8))
               (func (export \"analyze\") (param i32 i32) (result i64)
                 (call $fingerprint (i32.const 1) (i32.add (local.get 0) (local.get 1)))
                 (i64.or (i64.shl (i64.extend_i32_u (local.get 0)) (i64.const 32)) (i64.const 10))))",
        )
        .unwrap();
        let output = call(&wasm, b"{}", vec![vec![], vec![1, 0x0203_0405]], 1_000_000).unwrap();
        assert_eq!(output, b"{}\x01\0\0\0\x05\x04\x03\x02");
    }

    #[test]
    fn a_plugin_cannot_run_forever_or_take_all_memory() {
        let endless = error("(loop (br 0)) (i32.const 0)", "(i64.const 0)", "");
        assert!(endless.contains("fuel"), "{endless}");
        let greedy = error("(memory.grow (i32.const 1024))", "(i64.const 0)", "");
        assert!(greedy.contains("limit"), "{greedy}");
    }

    #[test]
    fn a_plugin_can_import_only_fingerprints() {
        let import = "(import \"jelly\" \"open\" (func))";
        let undeclared = error("(i32.const 0)", "(i64.const 0)", import);
        assert!(undeclared.contains("open"), "{undeclared}");
    }

    #[test]
    fn addresses_from_a_plugin_are_checked() {
        for (alloc, analyze, expected) in [
            ("(i32.const -1)", "(i64.const 0)", "bad buffer"),
            ("(i32.const 65535)", "(i64.const 0)", "bad buffer"),
            ("(i32.const 0)", "(i64.const -1)", "too much"),
            (
                "(i32.const 0)",
                "(i64.const 0xffffffff00000001)",
                "bad address",
            ),
            (
                "(i32.const 0)",
                "(i64.const 0x0000ffff00000002)",
                "bad address",
            ),
        ] {
            let error = error(alloc, analyze, "");
            assert!(error.contains(expected), "{alloc} {analyze}: {error}");
        }
        for (arguments, expected) in [
            ("(i32.const 1) (i32.const 0)", "unknown item"),
            ("(i32.const 0) (i32.const -1)", "no room"),
            ("(i32.const 0) (i32.const 65525)", "no room"),
        ] {
            let analyze = format!("(call $fingerprint {arguments}) (i64.const 0)");
            let import = "(import \"jelly\" \"fingerprint\" (func $fingerprint (param i32 i32)))";
            let error = error("(i32.const 0)", &analyze, import);
            assert!(error.contains(expected), "{arguments}: {error}");
        }
    }

    #[test]
    fn a_module_for_another_version_is_refused() {
        let error = failure("(module (memory (export \"memory\") 1))");
        assert!(error.contains("version 1"), "{error}");
    }
}
