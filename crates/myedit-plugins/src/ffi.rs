//! `#[repr(C)]` mirrors of the plug-in SDK structures used by the host,
//! translated from `third_party/emeditor-plugin-sdk/plugin.h`
//! (Copyright (c) 2018 Emurasoft, Inc., MIT license). x64 layouts are
//! checked at compile time.

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::c_void;

pub type HWND = *mut c_void;
pub type BOOL = i32;
pub type LPCWSTR = *const u16;
pub type LPWSTR = *mut u16;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct POINT_PTR {
    pub x: isize,
    pub y: isize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct GET_LINE_INFO {
    pub cch: usize,
    pub flags: u32,
    pub yLine: usize,
    pub byteCrLf: u8,
    /// v21.8+: only read when `HIWORD(flags) == USE_HDOC`.
    pub hDoc: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CUSTOM_BAR_INFO {
    pub cbSize: usize,
    pub hwndCustomBar: HWND,
    pub hwndClient: HWND,
    pub pszTitle: LPCWSTR,
    pub iPos: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CUSTOM_BAR_CLOSE_INFO {
    pub nID: u32,
    pub iPos: i32,
    pub dwFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct REG_SET_VALUE_INFO {
    pub cbSize: usize,
    pub dwKey: u32,
    pub pszConfig: LPCWSTR,
    pub pszValue: LPCWSTR,
    pub dwType: u32,
    pub lpData: *const u8,
    pub cbData: u32,
    pub dwFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct REG_QUERY_VALUE_INFO {
    pub cbSize: usize,
    pub dwKey: u32,
    pub pszConfig: LPCWSTR,
    pub pszValue: LPCWSTR,
    pub dwType: u32,
    pub lpData: *mut u8,
    pub lpcbData: *mut u32,
    pub dwFlags: u32,
}

/// `MATCH_REGEX_INFO` and `MATCH_REGEX_INFO_EX` share this layout on x64
/// (`UINT nFlags` + padding vs `UINT64 nFlags`): only the low 32 flag bits
/// are used.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MATCH_REGEX_INFO_EX {
    pub cbSize: usize,
    pub nFlags: u64,
    pub pszRegex: LPCWSTR,
    pub pszText: LPCWSTR,
    pub pszReplace: LPCWSTR,
    pub pszResult: LPWSTR,
    pub cchResult: u32,
}

/// Common prefix of `FIND_REGEX_INFO`, `_EX_OLD` and `_EX` (same layout up
/// to `cchResult`; see [`MATCH_REGEX_INFO_EX`] about the flags).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FIND_REGEX_INFO {
    pub cbSize: usize,
    pub nFlags: u64,
    pub pszRegex: LPCWSTR,
    pub pszText: LPCWSTR,
    pub ppszStart: *mut LPCWSTR,
    pub ppszEnd: *mut LPCWSTR,
    pub ppszNext: *mut LPCWSTR,
    pub pszReplace: LPCWSTR,
    pub pszResult: LPWSTR,
    pub cchResult: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BACK_REF {
    pub cchBegin: u32,
    pub cchEnd: u32,
}

pub const MAX_BACK_REF: usize = 1001;

/// The v15.9+ tail of `FIND_REGEX_INFO_EX` after the common prefix.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FIND_REGEX_INFO_EX_TAIL {
    pub pszStartAt: LPCWSTR,
    pub nBackRefResult: u32,
    pub nBackRefBuf: u32,
    // BACK_REF BackRef[MAX_BACK_REF] follows.
}

pub const FIND_REGEX_INFO_SIZE: usize = 80;
pub const FIND_REGEX_INFO_EX_SIZE: usize = 96 + 8 * MAX_BACK_REF;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct INFO_EX_DATA {
    pub cbSize: u32,
    pub nCmd: u32,
    pub hDoc: *mut c_void,
    pub lParam: isize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct STRING_BUF {
    pub pBuf: LPWSTR,
    pub cchBuf: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LOAD_FILE_INFO_EX {
    pub cbSize: usize,
    pub nCP: u32,
    pub bDetectUnicode: BOOL,
    pub bDetectAll: BOOL,
    pub bDetectCharset: BOOL,
    pub bDetectUTF8: BOOL,
    pub nFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct LOAD_FILE_INFO_EX_V2 {
    pub base: LOAD_FILE_INFO_EX,
    pub xCursor: isize,
    pub yCursor: isize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EXEC_PLUGIN_INFO {
    pub cbSize: u32,
    pub nFlags: i32,
    pub pszName: LPCWSTR,
    pub wParam: usize,
    pub lParam: isize,
    pub nResult: isize,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ACCEL {
    pub fVirt: u8,
    pub key: u16,
    pub cmd: u16,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<POINT_PTR>() == 16);
    assert!(size_of::<GET_LINE_INFO>() == 40);
    assert!(size_of::<CUSTOM_BAR_INFO>() == 40);
    assert!(size_of::<CUSTOM_BAR_CLOSE_INFO>() == 12);
    assert!(size_of::<REG_SET_VALUE_INFO>() == 56);
    assert!(size_of::<REG_QUERY_VALUE_INFO>() == 64);
    assert!(size_of::<MATCH_REGEX_INFO_EX>() == 56);
    assert!(size_of::<FIND_REGEX_INFO>() == FIND_REGEX_INFO_SIZE);
    assert!(size_of::<FIND_REGEX_INFO>() + size_of::<FIND_REGEX_INFO_EX_TAIL>() == 96);
    assert!(FIND_REGEX_INFO_EX_SIZE == 8104);
    assert!(size_of::<INFO_EX_DATA>() == 24);
    assert!(size_of::<STRING_BUF>() == 16);
    assert!(size_of::<LOAD_FILE_INFO_EX>() == 32);
    assert!(size_of::<LOAD_FILE_INFO_EX_V2>() == 48);
    assert!(size_of::<EXEC_PLUGIN_INFO>() == 40);
    assert!(size_of::<ACCEL>() == 6);
};

/// `MAKEWPARAM` / `LOWORD` / `HIWORD` helpers.
pub fn loword(v: usize) -> u32 {
    (v & 0xFFFF) as u32
}

pub fn hiword(v: usize) -> u32 {
    ((v >> 16) & 0xFFFF) as u32
}

pub fn makewparam(lo: u32, hi: u32) -> usize {
    ((lo & 0xFFFF) | ((hi & 0xFFFF) << 16)) as usize
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TEMP_INFO {
    pub cbSize: usize,
    pub pszTempText: LPCWSTR,
    pub pszTitle: LPCWSTR,
    pub pszIconPath: LPCWSTR,
    pub pszConfig: LPCWSTR,
    pub ptInitialCaret: POINT_PTR,
    pub nID: u32,
    pub nEncoding: u32,
    pub nFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SEL_INFO {
    pub cbSize: usize,
    pub ptStart: POINT_PTR,
    pub ptEnd: POINT_PTR,
    pub ptCaret: POINT_PTR,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ATTR_INFO {
    pub cbSize: usize,
    pub ptLogical: POINT_PTR,
    pub nFlags: u32,
    pub nAttr: u32,
    pub szConfigScope: [u16; 260],
    pub szConfigDoc: [u16; 260],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct GET_COLOR_INFO {
    pub cbSize: u32,
    pub bFind: BOOL,
    pub nIndex: u32,
    pub clrText: u32,
    pub clrBack: u32,
    pub nAttr: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TOOLBAR_INFO {
    pub cbSize: usize,
    pub hwndRebar: HWND,
    pub hwndClient: HWND,
    pub pszTitle: LPCWSTR,
    pub nMask: u32,
    pub nID: u32,
    pub nFlags: u32,
    pub fStyle: u32,
    pub cxMinChild: u32,
    pub cyMinChild: u32,
    pub cx: u32,
    pub cxIdeal: u32,
    pub nBand: u32,
    pub wPlugInCmdID: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PROCESS_INFO {
    pub cbSize: usize,
    pub pszAppName: LPCWSTR,
    pub pszCmdLine: LPCWSTR,
    pub pszDir: LPCWSTR,
    pub nFlags: u32,
    pub nCP: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SIZE_PTR {
    pub cx: isize,
    pub cy: isize,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<TEMP_INFO>() == 72);
    assert!(size_of::<SEL_INFO>() == 56);
    assert!(size_of::<ATTR_INFO>() == 1072);
    assert!(size_of::<GET_COLOR_INFO>() == 24);
    assert!(size_of::<TOOLBAR_INFO>() == 72);
    assert!(size_of::<PROCESS_INFO>() == 40);
    assert!(size_of::<SIZE_PTR>() == 16);
};
