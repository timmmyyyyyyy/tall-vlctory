//! Regression tests for distinct heap handles used by buffer size queries.

use super::{lower_with, root, texture_tables, S_ENDPGM};
use crate::native::{ResourceType, RootParam, RootType, UsedResource};

fn buffer_table() -> (Vec<RootParam>, Vec<UsedResource>) {
    (
        vec![root(RootType::Table, 0, 0), root(RootType::Constants, 1, 1)],
        vec![UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 4,
            dwords: 4,
            user_data: 0,
            slot: 0,
        }],
    )
}

#[test]
fn a_buffer_size_query_does_not_share_its_handle_with_the_load() {
    // The record count of the buffer at s0 and an indexed read use one descriptor load.
    let words = [
        0xBE84_0300,
        0xBE85_0380,
        0xF408_0202,
        0xFA00_0000,
        0x810C_C10A,
        0x7E04_020C,
        0xE030_2000,
        0x8002_0102,
        0xD834_0000,
        0x0000_0100,
        S_ENDPGM,
    ];
    let (layout, used) = buffer_table();
    let lowered = lower_with(&words, layout, used).unwrap();
    assert_eq!(lowered.entry_handles, 1);
    assert_eq!(lowered.size_entry_handles, 1);
}

#[test]
fn a_buffer_sized_at_each_reload_reuses_only_its_size_handle() {
    // Two descriptor reloads each read the record count; the access still has its own handle.
    let words = [
        0xBE84_0300,
        0xBE85_0380,
        0xF408_0202,
        0xFA00_0000,
        0x810C_C10A,
        0xF408_0202,
        0xFA00_0000,
        0x810C_0C0A,
        0x7E04_020C,
        0xE030_2000,
        0x8002_0102,
        0xD834_0000,
        0x0000_0100,
        S_ENDPGM,
    ];
    let (layout, used) = buffer_table();
    let lowered = lower_with(&words, layout, used).unwrap();
    assert_eq!(lowered.entry_handles, 1);
    assert_eq!(lowered.size_entry_handles, 1);
}

#[test]
fn image_size_read_as_data_keeps_the_sample_handle() {
    // The texture is sampled and its descriptor width is also read as data.
    let words = [
        0xBE84_0300,
        0xBE85_0380,
        0xBE86_0301,
        0xBE87_0380,
        0xF408_0203,
        0xFA00_0000,
        0xF40C_0302,
        0xFA00_0000,
        0x7E04_0D00,
        0x7E06_0302,
        0xD54E_0008,
        0x0278_1A0E,
        0xF09C_0F08,
        0x0043_0C02,
        0xD834_0000,
        0x0000_0800,
        0xD834_0000,
        0x0000_0C00,
        S_ENDPGM,
    ];
    let (layout, used) = texture_tables();
    let lowered = lower_with(&words, layout, used).unwrap();
    assert_eq!(lowered.entry_handles, 2);
    assert_eq!(lowered.size_entry_handles, 0);
}
