//! `new ActiveXObject("ProgID")`: a late-bound COM (IDispatch) bridge for
//! macros, enough for the usual scripts (`Scripting.FileSystemObject`,
//! `WScript.Shell`, `Scripting.Dictionary`, `ADODB.Stream`...). Windows
//! only; elsewhere every call fails with a clear message.
//!
//! The objects live on the macro's worker thread (a single-threaded COM
//! apartment initialised on first use) in a handle table; the prelude
//! wraps a handle `{"$com": n}` in a proxy and calls [`call`] with
//! `op` = `create` / `get` / `put` / `call` / `enum`. Values travel as
//! JSON: strings, numbers, booleans, null, arrays (of an enumeration) and
//! handles. [`shutdown`] releases everything when the macro ends.

use serde_json::{json, Value};

/// Runs one bridge operation; the reply is `{"v": value}` or `{"e": msg}`
/// (like `__host`).
pub fn call(op: &str, handle: f64, name: &str, args: &str) -> String {
    let args: Vec<Value> = serde_json::from_str(args).unwrap_or_default();
    match imp::call(op, handle as usize, name, &args) {
        Ok(v) => json!({ "v": v }).to_string(),
        Err(e) => json!({ "e": e }).to_string(),
    }
}

/// Releases every object of this thread and leaves the COM apartment.
pub fn shutdown() {
    imp::shutdown();
}

#[cfg(not(windows))]
mod imp {
    use serde_json::Value;

    pub fn call(_op: &str, _h: usize, name: &str, _args: &[Value]) -> Result<Value, String> {
        Err(format!(
            "ActiveXObject(\"{name}\"): los objetos COM solo están disponibles en Windows"
        ))
    }

    pub fn shutdown() {}
}

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    use serde_json::{json, Value};
    use windows_sys::core::{BSTR, GUID, HRESULT};
    use windows_sys::Win32::Foundation::{SysAllocStringLen, SysFreeString, SysStringLen};
    use windows_sys::Win32::System::Com::{
        CLSIDFromProgID, CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, DISPATCH_METHOD, DISPATCH_PROPERTYGET,
        DISPATCH_PROPERTYPUT, DISPPARAMS, EXCEPINFO, FUNCDESC, INVOKEKIND, TYPEATTR,
    };
    use windows_sys::Win32::System::Variant::{
        VariantChangeType, VariantClear, VariantCopyInd, VARIANT, VT_BOOL, VT_BSTR, VT_BYREF,
        VT_DISPATCH, VT_EMPTY, VT_I4, VT_NULL, VT_R8, VT_UNKNOWN,
    };

    const IID_IDISPATCH: GUID = GUID::from_u128(0x00020400_0000_0000_c000_000000000046);
    const IID_IENUMVARIANT: GUID = GUID::from_u128(0x00020404_0000_0000_c000_000000000046);
    const IID_NULL: GUID = GUID::from_u128(0);
    const DISPID_VALUE: i32 = 0;
    const DISPID_NEWENUM: i32 = -4;
    const DISPID_PROPERTYPUT: i32 = -3;
    const DISP_E_EXCEPTION: HRESULT = 0x8002_0009_u32 as i32;
    const DISP_E_MEMBERNOTFOUND: HRESULT = 0x8002_0003_u32 as i32;
    const DISP_E_BADPARAMCOUNT: HRESULT = 0x8002_000E_u32 as i32;
    const DISP_E_PARAMNOTOPTIONAL: HRESULT = 0x8002_000F_u32 as i32;
    const LOCALE_USER_DEFAULT: u32 = 0x0400;
    /// Most items an enumeration (`new Enumerator(...)`) materialises.
    const MAX_ITEMS: usize = 1_000_000;

    // Raw vtables of the few interfaces used (layout of the Windows SDK).
    #[repr(C)]
    struct UnknownVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct DispatchVtbl {
        base: UnknownVtbl,
        get_type_info_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        get_type_info:
            unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> HRESULT,
        get_ids_of_names: unsafe extern "system" fn(
            *mut c_void,
            *const GUID,
            *const *const u16,
            u32,
            u32,
            *mut i32,
        ) -> HRESULT,
        invoke: unsafe extern "system" fn(
            *mut c_void,
            i32,
            *const GUID,
            u32,
            u16,
            *mut DISPPARAMS,
            *mut VARIANT,
            *mut EXCEPINFO,
            *mut u32,
        ) -> HRESULT,
    }

    #[repr(C)]
    struct TypeInfoVtbl {
        base: UnknownVtbl,
        get_type_attr: unsafe extern "system" fn(*mut c_void, *mut *mut TYPEATTR) -> HRESULT,
        get_type_comp: usize,
        get_func_desc: unsafe extern "system" fn(*mut c_void, u32, *mut *mut FUNCDESC) -> HRESULT,
        _unused: [usize; 13],
        release_type_attr: unsafe extern "system" fn(*mut c_void, *mut TYPEATTR),
        release_func_desc: unsafe extern "system" fn(*mut c_void, *mut FUNCDESC),
    }

    #[repr(C)]
    struct EnumVariantVtbl {
        base: UnknownVtbl,
        next: unsafe extern "system" fn(*mut c_void, u32, *mut VARIANT, *mut u32) -> HRESULT,
    }

    unsafe fn vtbl<T>(p: *mut c_void) -> &'static T {
        &**(p as *mut *const T)
    }

    unsafe fn release(p: *mut c_void) {
        if !p.is_null() {
            (vtbl::<UnknownVtbl>(p).release)(p);
        }
    }

    #[derive(Default)]
    struct State {
        initialised: bool,
        objects: Vec<Option<*mut c_void>>,
    }

    thread_local!(static STATE: RefCell<State> = RefCell::new(State::default()));

    fn store(p: *mut c_void) -> usize {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.objects.push(Some(p));
            s.objects.len() - 1
        })
    }

    fn object(h: usize) -> Result<*mut c_void, String> {
        STATE
            .with(|s| s.borrow().objects.get(h).copied().flatten())
            .ok_or_else(|| "objeto COM no válido".to_string())
    }

    pub fn shutdown() {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            for p in s.objects.drain(..).flatten() {
                unsafe { release(p) };
            }
            if std::mem::take(&mut s.initialised) {
                unsafe { CoUninitialize() };
            }
        });
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn bstr(s: &str) -> BSTR {
        let w: Vec<u16> = s.encode_utf16().collect();
        unsafe { SysAllocStringLen(w.as_ptr(), w.len() as u32) }
    }

    fn from_bstr(b: BSTR) -> String {
        if b.is_null() {
            return String::new();
        }
        let n = unsafe { SysStringLen(b) } as usize;
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(b, n) })
    }

    fn hr_text(hr: HRESULT) -> String {
        match hr {
            DISP_E_MEMBERNOTFOUND => "el miembro no existe".into(),
            DISP_E_BADPARAMCOUNT => "número de argumentos incorrecto".into(),
            DISP_E_PARAMNOTOPTIONAL => "falta un argumento obligatorio".into(),
            _ => std::io::Error::from_raw_os_error(hr)
                .to_string()
                .trim()
                .to_string(),
        }
    }

    pub fn call(op: &str, h: usize, name: &str, args: &[Value]) -> Result<Value, String> {
        STATE.with(|s| {
            let mut s = s.borrow_mut();
            if !s.initialised {
                // S_FALSE (already initialised) is fine as well.
                let hr = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
                if hr < 0 {
                    return Err(format!("No se pudo iniciar COM: {}", hr_text(hr)));
                }
                s.initialised = true;
            }
            Ok(())
        })?;
        match op {
            "create" => create(name),
            "get" => get(object(h)?, name),
            "put" => {
                let v = args.first().cloned().unwrap_or(Value::Null);
                invoke(object(h)?, name, DISPATCH_PROPERTYPUT, &[v]).map(|_| Value::Null)
            }
            "call" => invoke(
                object(h)?,
                name,
                DISPATCH_METHOD | DISPATCH_PROPERTYGET,
                args,
            ),
            "enum" => enumerate(object(h)?),
            _ => Err(format!("operación COM desconocida: {op}")),
        }
    }

    fn create(progid: &str) -> Result<Value, String> {
        let fail = |hr| {
            format!(
                "ActiveXObject(\"{progid}\"): no se pudo crear el objeto COM ({})",
                hr_text(hr)
            )
        };
        let mut clsid: GUID = unsafe { std::mem::zeroed() };
        let hr = unsafe { CLSIDFromProgID(wide(progid).as_ptr(), &mut clsid) };
        if hr < 0 {
            return Err(fail(hr));
        }
        let mut p: *mut c_void = null_mut();
        let hr = unsafe {
            CoCreateInstance(
                &clsid,
                null_mut(),
                CLSCTX_INPROC_SERVER | CLSCTX_LOCAL_SERVER,
                &IID_IDISPATCH,
                &mut p,
            )
        };
        if hr < 0 || p.is_null() {
            return Err(fail(hr));
        }
        Ok(json!({ "$com": store(p) }))
    }

    fn dispid(p: *mut c_void, name: &str) -> Result<i32, String> {
        if name.is_empty() {
            return Ok(DISPID_VALUE);
        }
        let w = wide(name);
        let names = [w.as_ptr()];
        let mut id = 0i32;
        let hr = unsafe {
            (vtbl::<DispatchVtbl>(p).get_ids_of_names)(
                p,
                &IID_NULL,
                names.as_ptr(),
                1,
                LOCALE_USER_DEFAULT,
                &mut id,
            )
        };
        if hr < 0 {
            return Err(format!("objeto COM: «{name}» no existe"));
        }
        Ok(id)
    }

    /// Whether member `id` must be called (a method, or a property with
    /// parameters) rather than read, from the type information. `None`
    /// when the object has none.
    fn needs_call(p: *mut c_void, id: i32) -> Option<bool> {
        unsafe {
            let d = vtbl::<DispatchVtbl>(p);
            let mut count = 0;
            if (d.get_type_info_count)(p, &mut count) < 0 || count == 0 {
                return None;
            }
            let mut ti: *mut c_void = null_mut();
            if (d.get_type_info)(p, 0, LOCALE_USER_DEFAULT, &mut ti) < 0 || ti.is_null() {
                return None;
            }
            let t = vtbl::<TypeInfoVtbl>(ti);
            let mut attr: *mut TYPEATTR = null_mut();
            let mut found = None;
            if (t.get_type_attr)(ti, &mut attr) >= 0 && !attr.is_null() {
                let funcs = (*attr).cFuncs as u32;
                (t.release_type_attr)(ti, attr);
                for i in 0..funcs {
                    let mut fd: *mut FUNCDESC = null_mut();
                    if (t.get_func_desc)(ti, i, &mut fd) < 0 || fd.is_null() {
                        continue;
                    }
                    let f = &*fd;
                    let kind: INVOKEKIND = f.invkind;
                    if f.memid == id && kind != DISPATCH_PROPERTYPUT as INVOKEKIND && kind != 8 {
                        let params = f.cParams - f.cParamsOpt;
                        found = Some(kind == DISPATCH_METHOD as INVOKEKIND || params > 0);
                    }
                    (t.release_func_desc)(ti, fd);
                    if found.is_some() {
                        break;
                    }
                }
            }
            release(ti);
            found
        }
    }

    /// A member read: a property's value, or `{"$method": true}` when it
    /// is a method (the prelude then returns a function calling it).
    fn get(p: *mut c_void, name: &str) -> Result<Value, String> {
        let id = dispid(p, name)?;
        match needs_call(p, id) {
            Some(true) => return Ok(json!({ "$method": true })),
            Some(false) => {}
            None => {
                // No type information: try it as a property.
                return match invoke_id(p, id, DISPATCH_PROPERTYGET, &[]) {
                    Err((
                        DISP_E_MEMBERNOTFOUND | DISP_E_BADPARAMCOUNT | DISP_E_PARAMNOTOPTIONAL,
                        _,
                    )) => Ok(json!({ "$method": true })),
                    r => r.map_err(|(_, e)| format!("{name}: {e}")),
                };
            }
        }
        invoke_id(p, id, DISPATCH_PROPERTYGET, &[]).map_err(|(_, e)| format!("{name}: {e}"))
    }

    fn invoke(p: *mut c_void, name: &str, flags: u16, args: &[Value]) -> Result<Value, String> {
        let id = dispid(p, name)?;
        invoke_id(p, id, flags, args).map_err(|(_, e)| {
            if name.is_empty() {
                e
            } else {
                format!("{name}: {e}")
            }
        })
    }

    fn to_variant(v: &Value) -> Result<VARIANT, String> {
        let mut out: VARIANT = unsafe { std::mem::zeroed() };
        unsafe {
            let a = &mut out.Anonymous.Anonymous;
            match v {
                Value::Null => a.vt = VT_EMPTY,
                Value::Bool(b) => {
                    a.vt = VT_BOOL;
                    a.Anonymous.boolVal = if *b { -1 } else { 0 };
                }
                Value::Number(n) => match n.as_i64().and_then(|i| i32::try_from(i).ok()) {
                    Some(i) => {
                        a.vt = VT_I4;
                        a.Anonymous.lVal = i;
                    }
                    None => {
                        a.vt = VT_R8;
                        a.Anonymous.dblVal = n.as_f64().unwrap_or(0.0);
                    }
                },
                Value::String(s) => {
                    a.vt = VT_BSTR;
                    a.Anonymous.bstrVal = bstr(s);
                }
                Value::Object(o) => match o.get("$com").and_then(Value::as_u64) {
                    Some(h) => {
                        let p = object(h as usize)?;
                        (vtbl::<UnknownVtbl>(p).add_ref)(p);
                        a.vt = VT_DISPATCH;
                        a.Anonymous.pdispVal = p;
                    }
                    None => return Err(
                        "objeto COM: solo se pueden pasar textos, números, booleanos u objetos COM"
                            .into(),
                    ),
                },
                Value::Array(_) => {
                    return Err("objeto COM: no se pueden pasar arrays de JavaScript".into())
                }
            }
        }
        Ok(out)
    }

    /// Converts (and clears) a result.
    fn from_variant(mut v: VARIANT) -> Value {
        unsafe {
            if v.Anonymous.Anonymous.vt & VT_BYREF != 0 {
                let mut c: VARIANT = std::mem::zeroed();
                if VariantCopyInd(&mut c, &v) >= 0 {
                    VariantClear(&mut v);
                    v = c;
                }
            }
            let vt = v.Anonymous.Anonymous.vt;
            let out = match vt {
                VT_EMPTY | VT_NULL => Value::Null,
                VT_BOOL => json!(v.Anonymous.Anonymous.Anonymous.boolVal != 0),
                VT_BSTR => json!(from_bstr(v.Anonymous.Anonymous.Anonymous.bstrVal)),
                VT_DISPATCH | VT_UNKNOWN => {
                    let p = v.Anonymous.Anonymous.Anonymous.punkVal;
                    let mut d: *mut c_void = null_mut();
                    if !p.is_null()
                        && (vtbl::<UnknownVtbl>(p).query_interface)(p, &IID_IDISPATCH, &mut d) >= 0
                        && !d.is_null()
                    {
                        json!({ "$com": store(d) })
                    } else {
                        Value::Null
                    }
                }
                _ => {
                    // Numbers become doubles; dates, currency... text.
                    let mut c: VARIANT = std::mem::zeroed();
                    if VariantChangeType(&mut c, &v, 0, VT_R8) >= 0 {
                        json!(c.Anonymous.Anonymous.Anonymous.dblVal)
                    } else if VariantChangeType(&mut c, &v, 0, VT_BSTR) >= 0 {
                        let s = json!(from_bstr(c.Anonymous.Anonymous.Anonymous.bstrVal));
                        VariantClear(&mut c);
                        s
                    } else {
                        Value::Null
                    }
                }
            };
            VariantClear(&mut v);
            out
        }
    }

    fn invoke_id(
        p: *mut c_void,
        id: i32,
        flags: u16,
        args: &[Value],
    ) -> Result<Value, (HRESULT, String)> {
        // DISPPARAMS take the arguments last to first.
        let mut vars = Vec::with_capacity(args.len());
        for a in args.iter().rev() {
            match to_variant(a) {
                Ok(v) => vars.push(v),
                Err(e) => {
                    for mut v in vars {
                        unsafe { VariantClear(&mut v) };
                    }
                    return Err((0, e));
                }
            }
        }
        let mut put = DISPID_PROPERTYPUT;
        let mut params = DISPPARAMS {
            rgvarg: if vars.is_empty() {
                null_mut()
            } else {
                vars.as_mut_ptr()
            },
            rgdispidNamedArgs: if flags == DISPATCH_PROPERTYPUT {
                &mut put
            } else {
                null_mut()
            },
            cArgs: vars.len() as u32,
            cNamedArgs: (flags == DISPATCH_PROPERTYPUT) as u32,
        };
        let mut result: VARIANT = unsafe { std::mem::zeroed() };
        let mut ex: EXCEPINFO = unsafe { std::mem::zeroed() };
        let mut arg_err = 0u32;
        let hr = unsafe {
            (vtbl::<DispatchVtbl>(p).invoke)(
                p,
                id,
                &IID_NULL,
                LOCALE_USER_DEFAULT,
                flags,
                &mut params,
                &mut result,
                &mut ex,
                &mut arg_err,
            )
        };
        for mut v in vars {
            unsafe { VariantClear(&mut v) };
        }
        let desc = from_bstr(ex.bstrDescription);
        unsafe {
            SysFreeString(ex.bstrDescription);
            SysFreeString(ex.bstrSource);
            SysFreeString(ex.bstrHelpFile);
        }
        if hr < 0 {
            unsafe { VariantClear(&mut result) };
            let msg = if hr == DISP_E_EXCEPTION && !desc.is_empty() {
                desc
            } else {
                hr_text(hr)
            };
            return Err((hr, msg));
        }
        Ok(from_variant(result))
    }

    /// The items of a collection (`_NewEnum`), for `new Enumerator(c)`.
    fn enumerate(p: *mut c_void) -> Result<Value, String> {
        let mut result: VARIANT = unsafe { std::mem::zeroed() };
        let mut params = DISPPARAMS {
            rgvarg: null_mut(),
            rgdispidNamedArgs: null_mut(),
            cArgs: 0,
            cNamedArgs: 0,
        };
        let hr = unsafe {
            (vtbl::<DispatchVtbl>(p).invoke)(
                p,
                DISPID_NEWENUM,
                &IID_NULL,
                LOCALE_USER_DEFAULT,
                DISPATCH_METHOD | DISPATCH_PROPERTYGET,
                &mut params,
                &mut result,
                null_mut(),
                null_mut(),
            )
        };
        if hr < 0 {
            return Err(format!(
                "Enumerator: el objeto COM no es una colección ({})",
                hr_text(hr)
            ));
        }
        let unk = unsafe {
            match result.Anonymous.Anonymous.vt {
                VT_UNKNOWN | VT_DISPATCH => result.Anonymous.Anonymous.Anonymous.punkVal,
                _ => null_mut(),
            }
        };
        let mut en: *mut c_void = null_mut();
        let ok = !unk.is_null()
            && unsafe {
                (vtbl::<UnknownVtbl>(unk).query_interface)(unk, &IID_IENUMVARIANT, &mut en)
            } >= 0
            && !en.is_null();
        unsafe { VariantClear(&mut result) };
        if !ok {
            return Err("Enumerator: el objeto COM no es una colección".into());
        }
        let mut items = Vec::new();
        loop {
            let mut v: VARIANT = unsafe { std::mem::zeroed() };
            let mut got = 0u32;
            let hr = unsafe { (vtbl::<EnumVariantVtbl>(en).next)(en, 1, &mut v, &mut got) };
            if hr != 0 || got == 0 || items.len() >= MAX_ITEMS {
                unsafe { VariantClear(&mut v) };
                break;
            }
            items.push(from_variant(v));
        }
        unsafe { release(en) };
        Ok(Value::Array(items))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn v(r: String) -> Value {
        let r: Value = serde_json::from_str(&r).unwrap();
        assert!(r.get("e").is_none(), "{r}");
        r["v"].clone()
    }

    #[test]
    fn dictionary_round_trip() {
        let d = v(call("create", 0.0, "Scripting.Dictionary", "[]"));
        let h = d["$com"].as_f64().unwrap();
        assert_eq!(v(call("get", h, "Add", "[]")), json!({ "$method": true }));
        v(call("call", h, "Add", r#"["a", 1]"#));
        v(call("call", h, "Add", r#"["b", "dos"]"#));
        assert_eq!(v(call("get", h, "Count", "[]")), json!(2.0));
        assert_eq!(v(call("call", h, "Item", r#"["b"]"#)), json!("dos"));
        assert_eq!(v(call("call", h, "Exists", r#"["zz"]"#)), json!(false));
        assert_eq!(v(call("enum", h, "", "[]")), json!(["a", "b"]));
        let e: Value = serde_json::from_str(&call("create", 0.0, "No.Existe.Nunca", "[]")).unwrap();
        assert!(e["e"].as_str().unwrap().contains("COM"));
        shutdown();
    }
}
