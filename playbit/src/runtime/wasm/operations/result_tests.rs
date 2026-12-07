#![allow(clippy::unwrap_used, reason = "Tests assert successful fixture operations.")]
use super::tests::{backends, context};
use super::*;
use crate::runtime::linear_memory::layout::{
    data::{range, volume, volumes},
    environment::{argument, arguments, capabilities, participant},
};
use crate::runtime::{
    TEST_FUEL,
    syscall::{Host, Opcode, Participant},
    wasm::{ExecutionBackend, Runtime},
};
use std::sync::Arc;
use wasmtime::{Instance, Store};

#[derive(Default)]
struct DataHost {
    root: Option<crate::runtime::host::files::Root>,
    file_capacity: Arc<crate::runtime::host::files::capacity::Capacity>,
}
impl Host for DataHost {
    fn file_capacity(&self) -> Arc<crate::runtime::host::files::capacity::Capacity> {
        self.file_capacity.clone()
    }
    fn supported_operations(&self) -> &[Opcode] {
        &[
            Opcode::FileReadBegin,
            Opcode::FileReadTake,
            Opcode::FileWriteBegin,
            Opcode::FileWriteTake,
        ]
    }
    fn file_roots(
        &mut self,
        _: &[crate::runtime::host::AvailableVolume],
    ) -> HostResult<Vec<crate::runtime::host::files::Root>> {
        if self.root.is_none() {
            self.root = Some(crate::runtime::host::files::Root {
                replaces: None,
                backing: playbit_api::abi::data::VOLUME_PLAYBIT,
                volume: [6; 16],
                grant: [6; 16],
                engine: 10,
                writable: true,
                credit: self
                    .file_capacity
                    .one(crate::runtime::host::files::capacity::Kind::File)?,
            });
        }
        Ok(vec![self.root.as_ref().unwrap().clone()])
    }
}
const MODULE: &str = r#"(module
    (import "playbit" "pb_syscall" (func $dispatch_caps (param i32 i64 i64 i64 i64 i64 i64) (result i64)))
    (import "playbit" "pb_syscall" (func $dispatch_args (param i32 i64 i64 i64 i64 i64 i64) (result i64)))
    (import "playbit" "pb_syscall" (func $dispatch_presence (param i32 i64 i64 i64 i64 i64 i64) (result i64)))
    (import "playbit" "pb_syscall" (func $dispatch_volumes (param i32 i64 i64 i64 i64 i64 i64) (result i64)))
    (func $caps (param i32) (result i32)
        (i32.wrap_i64 (call $dispatch_caps (i32.const 1)
            (i64.extend_i32_u (local.get 0)) (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0))))
    (func $args (param i32) (result i32)
        (i32.wrap_i64 (call $dispatch_args (i32.const 6)
            (i64.extend_i32_u (local.get 0)) (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0))))
    (func $presence (param i32 i32 i32 i32) (result i32)
        (i32.wrap_i64 (call $dispatch_presence (i32.const 10)
            (i64.extend_i32_u (local.get 0)) (i64.extend_i32_u (local.get 1))
            (i64.extend_i32_u (local.get 2)) (i64.extend_i32_u (local.get 3)) (i64.const 0) (i64.const 0))))
    (func $volumes (param i32) (result i32)
        (i32.wrap_i64 (call $dispatch_volumes (i32.const 7)
            (i64.extend_i32_u (local.get 0)) (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0))))

    (memory (export "memory") 64 256)
    (func (export "caps") (param i32) (result i32) local.get 0 call $caps)
    (func (export "args") (param i32) (result i32) local.get 0 call $args)
    (func (export "presence") (param i32 i32 i32 i32) (result i32) local.get 0 local.get 1 local.get 2 local.get 3 call $presence)
    (func (export "volumes") (param i32) (result i32) local.get 0 call $volumes))"#;

fn fixture(backend: ExecutionBackend) -> (Store<WasmState>, Instance) {
    let runtime =
        Runtime::with_backend_and_fuel_limit(backend, std::num::NonZeroU64::new(TEST_FUEL))
            .unwrap();
    let module = runtime.compile_app(&wat::parse_str(MODULE).unwrap()).unwrap();
    let mut context = context();
    context.volumes[0].tags = vec!["test".into()];
    context.startup_arguments.insert("mode".into(), "demo".into());
    context.participants.push(Participant {
        account_id: [1; 16],
        device_id: [2; 16],
        instance_id: [3; 16],
        build_id: [5; 32],
        display_name: String::new(),
    });
    let state = WasmState::new(context, Box::new(DataHost::default()), runtime.fuel_limit).unwrap();
    let mut store = Store::new(&runtime.engine, state);
    store.set_fuel(TEST_FUEL).unwrap();
    let mut linker = Linker::new(&runtime.engine);
    define(&mut linker).unwrap();
    let instance = linker.instantiate(&mut store, &module).unwrap();
    (store, instance)
}

fn word(memory: &mut [u8], offset: usize, value: u32) {
    memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
fn number(memory: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(memory[offset..offset + 4].try_into().unwrap())
}
fn buffer(memory: &mut [u8], descriptor: usize, data: u32, capacity: u32) {
    word(memory, descriptor, data);
    word(memory, descriptor + 4, capacity);
    word(memory, descriptor + 8, 0xcccccccc);
}
fn only_counts_changed(before: &[u8], after: &[u8], counts: &[(usize, u32)]) {
    let mut expected = before.to_vec();
    for &(offset, value) in counts {
        word(&mut expected, offset, value);
    }
    assert_eq!(
        expected.iter().zip(after).position(|(a, b)| a != b),
        None,
        "unexpected memory change"
    );
}
fn record_buffer(memory: &mut [u8], descriptor: usize, data: u32, capacity: u32, size: u32) {
    buffer(memory, descriptor, data, capacity);
    word(memory, descriptor + 12, size);
    for index in 0..capacity as usize {
        word(memory, data as usize + index * size as usize, size);
        word(memory, data as usize + index * size as usize + 4, 0);
    }
}
fn metadata_outputs(data: &mut [u8], name: &str, capacity: u32, bytes: u32) {
    let (size, offset, element) = match name {
        "caps" => (capabilities::SIZEOF, capabilities::NAMES_DATA, range::SIZEOF),
        "args" => (arguments::SIZEOF, arguments::ARGUMENTS_DATA, argument::SIZEOF),
        _ => (volumes::SIZEOF, volumes::VOLUMES_DATA, volume::SIZEOF),
    };
    data[128..128 + size as usize].fill(0);
    word(data, 128, size);
    record_buffer(data, 128 + offset, if capacity == 0 { 0 } else { 256 }, capacity, element);
    if name == "volumes" {
        record_buffer(
            data,
            128 + volumes::TAGS_DATA,
            if capacity == 0 { 0 } else { 4096 },
            capacity,
            range::SIZEOF,
        );
        buffer(data, 128 + volumes::BYTES_DATA, if bytes == 0 { 0 } else { 6144 }, bytes);
    } else {
        buffer(data, 128 + capabilities::BYTES_DATA, if bytes == 0 { 0 } else { 4096 }, bytes);
    }
}
#[test]
fn metadata_short_results_only_publish_counts_then_return_disjoint_arrays() {
    for &backend in backends() {
        let (mut store, instance) = fixture(backend);
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        for name in ["caps", "args", "volumes"] {
            let call = instance.get_typed_func::<u32, i32>(&mut store, name).unwrap();
            metadata_outputs(memory.data_mut(&mut store), name, 0, 0);
            let before = memory.data(&store).to_vec();
            assert_eq!(call.call(&mut store, 128).unwrap(), -11, "{name}");
            let counts = match name {
                "caps" => vec![
                    (128 + capabilities::NAMES_COUNT, store.data().app.supported.len() as u32),
                    (
                        128 + capabilities::BYTES_COUNT,
                        store
                            .data()
                            .app
                            .supported
                            .iter()
                            .map(|op| op.capability().len() as u32)
                            .sum(),
                    ),
                ],
                "args" => {
                    vec![(128 + arguments::ARGUMENTS_COUNT, 1), (128 + arguments::BYTES_COUNT, 8)]
                }
                _ => vec![
                    (128 + volumes::VOLUMES_COUNT, 1),
                    (128 + volumes::TAGS_COUNT, 1),
                    (128 + volumes::BYTES_COUNT, 8),
                ],
            };
            only_counts_changed(&before, memory.data(&store), &counts);
            metadata_outputs(
                memory.data_mut(&mut store),
                name,
                counts[0].1,
                counts.last().unwrap().1,
            );
            assert_eq!(call.call(&mut store, 128).unwrap(), 0, "{name}");
            match name {
                "args" => assert_eq!(&memory.data(&store)[4096..4104], b"modedemo"),
                "volumes" => {
                    assert_eq!(
                        &memory.data(&store)[256 + volume::ID..256 + volume::ID + 16],
                        &[6; 16]
                    );
                    assert_eq!(
                        &memory.data(&store)[256 + volume::GRANT_ID..256 + volume::GRANT_ID + 16],
                        &[6; 16]
                    );
                    assert_eq!(
                        number(memory.data(&store), 256 + volume::FLAGS),
                        playbit_api::abi::data::VOLUME_ROOT
                            | playbit_api::abi::data::VOLUME_PLAYBIT
                    );
                    assert_eq!(&memory.data(&store)[6144..6152], b"Roottest");
                }
                _ => assert_eq!(
                    number(memory.data(&store), 128 + capabilities::NAMES_COUNT),
                    store.data().app.supported.len() as u32
                ),
            }
        }
    }
}
#[test]
fn metadata_rejects_descriptor_array_and_cross_array_aliases_without_writes() {
    for &backend in backends() {
        let (mut store, instance) = fixture(backend);
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        for name in ["caps", "args", "volumes"] {
            let call = instance.get_typed_func::<u32, i32>(&mut store, name).unwrap();
            let first =
                if name == "volumes" { volumes::VOLUMES_DATA } else { capabilities::NAMES_DATA };
            for (pointer, capacity) in [(128, 1), (0, 1), (4194303, 1), (256, u32::MAX)] {
                metadata_outputs(memory.data_mut(&mut store), name, 1, 8);
                word(memory.data_mut(&mut store), 128 + first, pointer);
                word(memory.data_mut(&mut store), 128 + first + 4, capacity);
                let before = memory.data(&store).to_vec();
                assert!(call.call(&mut store, 128).unwrap() < 0, "{name}");
                assert_eq!(
                    memory.data(&store).iter().zip(&before).position(|(a, b)| a != b),
                    None,
                    "unexpected memory change"
                );
            }
            metadata_outputs(memory.data_mut(&mut store), name, 1, 8);
            let bytes =
                if name == "volumes" { volumes::BYTES_DATA } else { capabilities::BYTES_DATA };
            word(memory.data_mut(&mut store), 128 + bytes, 256);
            let before = memory.data(&store).to_vec();
            assert_eq!(call.call(&mut store, 128).unwrap(), -3);
            assert_eq!(
                memory.data(&store).iter().zip(&before).position(|(a, b)| a != b),
                None,
                "unexpected memory change"
            );
        }
    }
}

#[test]
fn maximum_metadata_arrays_fit() {
    for &backend in backends() {
        let (mut store, instance) = fixture(backend);
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        let generation = store.data().app.generation;
        let participants = (0_u32..1024)
            .map(|index| {
                let mut instance_id = [0; 16];
                instance_id[..4].copy_from_slice(&index.to_le_bytes());
                Participant {
                    account_id: [8; 16],
                    device_id: [2; 16],
                    instance_id,
                    build_id: [5; 32],
                    display_name: "é".repeat(128),
                }
            })
            .collect();
        store.data_mut().app.set_participants(u64::from(generation), participants).unwrap();
        let presence =
            instance.get_typed_func::<(u32, u32, u32, u32), i32>(&mut store, "presence").unwrap();
        assert_eq!(presence.call(&mut store, (0, 0, participant::SIZEOF, 160)).unwrap(), -11);
        assert_eq!(number(memory.data(&store), 160), 1024);
        // Older guests could reserve extra bytes in each slot of their own array.
        record_buffer(memory.data_mut(&mut store), 128, 65536, 1024, 96);
        for index in 0..1024 {
            let offset = 65536 + index * 96;
            memory.data_mut(&mut store)[offset + 88..offset + 96].fill(0x55);
        }
        assert_eq!(presence.call(&mut store, (65536, 1024, 96, 160)).unwrap(), 0);
        for index in 0..1024 {
            let offset = 65536 + index * 96;
            assert_eq!(number(memory.data(&store), offset), 96);
            assert_eq!(number(memory.data(&store), offset + participant::WRITTEN), 88);
            assert_eq!(
                number(memory.data(&store), offset + participant::INSTANCE_ID),
                index as u32
            );
            assert_eq!(&memory.data(&store)[offset + 88..offset + 96], &[0x55; 8]);
        }
        record_buffer(memory.data_mut(&mut store), 128, 65536, 1024, participant::SIZEOF);
        assert_eq!(presence.call(&mut store, (65536, 1024, participant::SIZEOF, 160)).unwrap(), 0);
        assert_eq!(
            number(
                memory.data(&store),
                65536 + 1023 * participant::SIZEOF as usize + participant::INSTANCE_ID
            ),
            1023
        );
        assert_eq!(
            &memory.data(&store)[65536 + participant::BUILD_ID..65536 + participant::BUILD_ID + 32],
            &[5; 32]
        );
        assert_eq!(
            &memory.data(&store)
                [65536 + participant::DISPLAY_NAME..65536 + participant::SIZEOF as usize],
            "é".repeat(128).as_bytes()
        );
        for (pointer, count, output, status) in [
            (65536, 1025, 160, -9),
            (65536, 1024, 65536, -3),
            (0, 1, 160, -3),
            (4194303, 1, 160, -3),
        ] {
            let before = memory.data(&store).to_vec();
            assert_eq!(
                presence.call(&mut store, (pointer, count, participant::SIZEOF, output)).unwrap(),
                status
            );
            assert_eq!(
                memory.data(&store).iter().zip(&before).position(|(a, b)| a != b),
                None,
                "unexpected memory change"
            );
        }
        store.data_mut().app.context.startup_arguments =
            (0..32).map(|i| (format!("arg{i:02}"), "x".repeat(900))).collect();
        metadata_outputs(memory.data_mut(&mut store), "args", 32, 32768);
        let args = instance.get_typed_func::<u32, i32>(&mut store, "args").unwrap();
        assert_eq!(args.call(&mut store, 128).unwrap(), 0);
        assert_eq!(number(memory.data(&store), 128 + arguments::BYTES_COUNT), 32 * 905);
    }
}

#[test]
fn volume_role_tail_preserves_released_array_strides() {
    use crate::runtime::syscall::{AvailableVolume, VolumeRights};
    for &backend in backends() {
        for (stride, capacity) in [(80, 80), (88, 84), (96, 88)] {
            let (mut store, instance) = fixture(backend);
            let available = (0_u8..3)
                .map(|index| AvailableVolume {
                    backing: playbit_api::abi::data::VOLUME_PLAYBIT,
                    source_epoch: [0; 16],
                    id: if index == 0 { [6; 16] } else { [0x40 + index; 16] },
                    name: format!("V{index}"),
                    tags: vec![],
                    rights: if index == 0 { VolumeRights::ALL } else { VolumeRights::READ },
                    is_root: index == 0,
                    role: u32::from(index) + 1,
                })
                .collect();
            store.data_mut().app.replace_volumes(available).unwrap();
            let memory = instance.get_memory(&mut store, "memory").unwrap();
            let bytes = memory.data_mut(&mut store);
            bytes[4096..4096 + 3 * stride + 16].fill(0xcc);
            word(bytes, 128, volumes::SIZEOF);
            record_buffer(bytes, 128 + volumes::VOLUMES_DATA, 4096, 3, stride as u32);
            for index in 0..3 {
                word(bytes, 4096 + index * stride, capacity as u32);
            }
            record_buffer(bytes, 128 + volumes::TAGS_DATA, 8192, 0, range::SIZEOF);
            buffer(bytes, 128 + volumes::BYTES_DATA, 8256, 64);
            let call = instance.get_typed_func::<u32, i32>(&mut store, "volumes").unwrap();
            assert_eq!(call.call(&mut store, 128).unwrap(), 0);
            let bytes = memory.data(&store);
            assert_eq!(number(bytes, 128 + volumes::VOLUMES_COUNT), 3);
            let written = capacity.min(84);
            for index in 0..3 {
                let row = 4096 + index * stride;
                assert_eq!(number(bytes, row), capacity as u32);
                assert_eq!(number(bytes, row + volume::WRITTEN), written as u32);
                let id = if index == 0 { [6; 16] } else { [0x40 + index as u8; 16] };
                assert_eq!(&bytes[row + volume::ID..row + volume::ID + 16], &id);
                if capacity >= 84 {
                    assert_eq!(number(bytes, row + volume::ROLE), index as u32 + 1);
                }
                assert!(bytes[row + written..row + stride].iter().all(|byte| *byte == 0xcc));
            }
            assert!(
                bytes[4096 + 3 * stride..4096 + 3 * stride + 16].iter().all(|byte| *byte == 0xcc)
            );
        }
    }
}

#[test]
fn maximum_volume_and_tag_arrays_preserve_ranges_and_capability_slots() {
    use crate::runtime::syscall::{AvailableVolume, VolumeRights};
    for &backend in backends() {
        let (mut store, instance) = fixture(backend);
        let volumes = (0_u32..256)
            .map(|index| {
                let mut id = [0; 16];
                id[..4].copy_from_slice(&(1000 + index).to_le_bytes());
                if index == 0 {
                    id = [6; 16];
                }
                AvailableVolume {
                    backing: playbit_api::abi::data::VOLUME_PLAYBIT,
                    source_epoch: [0; 16],
                    id,
                    name: format!("V{index}"),
                    tags: (0..64).map(|tag| format!("t{tag:02}")).collect(),
                    rights: if index == 0 { VolumeRights::ALL } else { VolumeRights::READ },
                    is_root: index == 0,
                    role: if index < 6 { index + 1 } else { 0 },
                }
            })
            .collect();
        store.data_mut().app.replace_volumes(volumes).unwrap();
        let memory = instance.get_memory(&mut store, "memory").unwrap();
        word(memory.data_mut(&mut store), 128, volumes::SIZEOF);
        record_buffer(
            memory.data_mut(&mut store),
            128 + volumes::VOLUMES_DATA,
            65536,
            256,
            volume::SIZEOF,
        );
        record_buffer(
            memory.data_mut(&mut store),
            128 + volumes::TAGS_DATA,
            1048576,
            16384,
            range::SIZEOF,
        );
        buffer(memory.data_mut(&mut store), 128 + volumes::BYTES_DATA, 2097152, 1048576);
        let call = instance.get_typed_func::<u32, i32>(&mut store, "volumes").unwrap();
        assert_eq!(call.call(&mut store, 128).unwrap(), 0);
        assert_eq!(number(memory.data(&store), 128 + volumes::VOLUMES_COUNT), 256);
        assert_eq!(number(memory.data(&store), 128 + volumes::TAGS_COUNT), 16384);
        for index in 0..6 {
            let record = 65536 + index * volume::SIZEOF as usize;
            assert_eq!(number(memory.data(&store), record + volume::WRITTEN), 84);
            assert_eq!(number(memory.data(&store), record + volume::ROLE), index as u32 + 1);
        }
        assert_eq!(
            number(
                memory.data(&store),
                65536 + 255 * volume::SIZEOF as usize + volume::TAGS_OFFSET
            ),
            255 * 64
        );
        assert_eq!(
            number(memory.data(&store), 65536 + 255 * volume::SIZEOF as usize + volume::TAGS_COUNT),
            64
        );
        let final_tag =
            number(memory.data(&store), 1048576 + 16383 * range::SIZEOF as usize + range::OFFSET)
                as usize;
        assert_eq!(&memory.data(&store)[2097152 + final_tag..2097152 + final_tag + 3], b"t63");
        word(memory.data_mut(&mut store), 128 + volumes::VOLUMES_CAPACITY, 257);
        let before = memory.data(&store).to_vec();
        assert_eq!(call.call(&mut store, 128).unwrap(), -9);
        assert_eq!(
            memory.data(&store).iter().zip(&before).position(|(a, b)| a != b),
            None,
            "unexpected memory change"
        );
    }
}
