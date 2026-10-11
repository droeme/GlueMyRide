//! Unit helpers for FIT scaled values.

#![allow(dead_code)]

pub fn valid_u8(v: u8) -> Option<u8> {
    if v == u8::MAX {
        None
    } else {
        Some(v)
    }
}

pub fn valid_u16(v: u16) -> Option<u16> {
    if v == u16::MAX {
        None
    } else {
        Some(v)
    }
}

pub fn valid_u32(v: u32) -> Option<u32> {
    if v == u32::MAX {
        None
    } else {
        Some(v)
    }
}

pub fn valid_i32(v: i32) -> Option<i32> {
    if v == i32::MAX {
        None
    } else {
        Some(v)
    }
}
