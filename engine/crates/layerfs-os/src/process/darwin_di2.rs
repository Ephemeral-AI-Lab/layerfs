//! Guarded `DiskImages2.framework` attach, Objective-C selector check, and
//! IOKit / DiskArbitration device queries on macOS.
use super::darwin_parse::cpath;
use nix::libc;
use std::{ffi::CString, fmt, io, path::Path, sync::OnceLock};

type Ptr = *mut libc::c_void;
type CPtr = *const libc::c_void;

const DISKIMAGES2_PATH: &str =
    "/System/Library/PrivateFrameworks/DiskImages2.framework/DiskImages2";

/// Kind of Objective-C selector on a class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjcMethodKind {
    /// Class method (`+selector`), checked on the metaclass.
    Class,
    /// Instance method (`-selector`), checked on the class.
    Instance,
}

/// One Objective-C class and the selectors it must implement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObjcClassRequirement<'a> {
    /// Objective-C class name.
    pub class: &'a str,
    /// Required selectors and whether each is a class or instance method.
    pub methods: &'a [(ObjcMethodKind, &'a str)],
}

/// Specific library, class, or Objective-C selector missing for `DiskImages2`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Di2Missing {
    /// A required dynamic library failed to `dlopen` or lacked a C symbol (`dlsym`).
    Runtime(String),
    /// A required Objective-C class was not registered.
    Class {
        /// Missing Objective-C class name.
        class: String,
    },
    /// A required Objective-C class or instance selector was not implemented.
    Method {
        /// Objective-C class name.
        class: String,
        /// Whether the missing selector is a class or instance method.
        kind: ObjcMethodKind,
        /// Missing Objective-C selector name.
        selector: String,
    },
}

impl fmt::Display for Di2Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Runtime(detail) => f.write_str(detail),
            Self::Class { class } => write!(f, "DiskImages2 class unavailable: {class}"),
            Self::Method {
                class,
                kind,
                selector,
            } => {
                let prefix = match kind {
                    ObjcMethodKind::Class => "+",
                    ObjcMethodKind::Instance => "-",
                };
                write!(
                    f,
                    "DiskImages2 class {class} lacks selector {prefix}[{class} {selector}]"
                )
            }
        }
    }
}

impl std::error::Error for Di2Missing {}

/// Result of checking `DiskImages2.framework` runtime, class, and selector
/// availability.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Di2Support {
    /// `DiskImages2.framework` and every required class and selector are present.
    Supported,
    /// `DiskImages2.framework` cannot be used safely because a dependency is missing.
    Unsupported(Di2Missing),
}

impl Di2Support {
    /// True when `DiskImages2.framework` and all checked classes and selectors are present.
    pub fn is_supported(&self) -> bool {
        matches!(self, Self::Supported)
    }

    /// The missing library, class, or selector when unsupported.
    pub fn missing(&self) -> Option<&Di2Missing> {
        match self {
            Self::Supported => None,
            Self::Unsupported(missing) => Some(missing),
        }
    }
}

/// Objective-C classes and selectors required by [`di2_attach`] and its error
/// formatting path.
pub const DI2_REQUIRED_CLASSES: &[ObjcClassRequirement<'static>] = &[
    ObjcClassRequirement {
        class: "NSString",
        methods: &[
            (ObjcMethodKind::Class, "stringWithUTF8String:"),
            (ObjcMethodKind::Instance, "UTF8String"),
        ],
    },
    ObjcClassRequirement {
        class: "NSURL",
        methods: &[
            (ObjcMethodKind::Class, "URLWithString:"),
            (ObjcMethodKind::Class, "fileURLWithPath:"),
        ],
    },
    ObjcClassRequirement {
        class: "NSArray",
        methods: &[(ObjcMethodKind::Class, "arrayWithObject:")],
    },
    ObjcClassRequirement {
        class: "NSError",
        methods: &[(ObjcMethodKind::Instance, "description")],
    },
    ObjcClassRequirement {
        class: "DiskImages2",
        methods: &[(ObjcMethodKind::Class, "attachWithParams:handle:error:")],
    },
    ObjcClassRequirement {
        class: "DIAttachParams",
        methods: &[
            (ObjcMethodKind::Class, "alloc"),
            (ObjcMethodKind::Instance, "initWithURL:error:"),
            (ObjcMethodKind::Instance, "initWithURL:shadowURLs:error:"),
            (ObjcMethodKind::Instance, "setAutoMount:"),
            (ObjcMethodKind::Instance, "setOnDiskCache:"),
            (ObjcMethodKind::Instance, "setBlockSize:"),
            (ObjcMethodKind::Instance, "setCommandSize:"),
            (ObjcMethodKind::Instance, "release"),
        ],
    },
    ObjcClassRequirement {
        class: "DIDeviceHandle",
        methods: &[(ObjcMethodKind::Instance, "BSDName")],
    },
];

#[allow(unsafe_code)]
struct Di2Base {
    objc_get_class: unsafe extern "C" fn(*const libc::c_char) -> Ptr,
    object_get_class: unsafe extern "C" fn(Ptr) -> Ptr,
    sel_register: unsafe extern "C" fn(*const libc::c_char) -> Ptr,
    class_responds: unsafe extern "C" fn(Ptr, Ptr) -> u8,
    objc_msg_send: CPtr,
    pool_push: unsafe extern "C" fn() -> Ptr,
    pool_pop: unsafe extern "C" fn(Ptr),
    io_service_matching: unsafe extern "C" fn(*const libc::c_char) -> Ptr,
    io_get_matching: unsafe extern "C" fn(u32, Ptr, *mut u32) -> i32,
    io_iter_next: unsafe extern "C" fn(u32) -> u32,
    io_create_prop: unsafe extern "C" fn(u32, CPtr, CPtr, u32) -> Ptr,
    io_get_parent: unsafe extern "C" fn(u32, *const libc::c_char, *mut u32) -> i32,
    io_retain: unsafe extern "C" fn(u32) -> i32,
    io_release: unsafe extern "C" fn(u32) -> i32,
    cf_str_create: unsafe extern "C" fn(CPtr, *const libc::c_char, u32) -> Ptr,
    cf_str_get: unsafe extern "C" fn(CPtr, *mut libc::c_char, isize, u32) -> u8,
    cf_release: unsafe extern "C" fn(CPtr),
    cf_dict_has: unsafe extern "C" fn(CPtr, CPtr) -> u8,
    da_session: unsafe extern "C" fn(CPtr) -> Ptr,
    da_disk: unsafe extern "C" fn(CPtr, CPtr, *const libc::c_char) -> Ptr,
    da_describe: unsafe extern "C" fn(CPtr) -> Ptr,
    da_volume_path: CPtr,
}

// SAFETY: loaded dynamic library symbols are immutable process-wide addresses.
#[allow(unsafe_code)]
unsafe impl Send for Di2Base {}
#[allow(unsafe_code)]
unsafe impl Sync for Di2Base {}

#[allow(unsafe_code)]
struct Di2Runtime {
    base: &'static Di2Base,
    cls_ns_string: Ptr,
    cls_ns_url: Ptr,
    cls_ns_array: Ptr,
    cls_di2: Ptr,
    cls_params: Ptr,
    sel_str_utf8: Ptr,
    sel_utf8: Ptr,
    sel_url_str: Ptr,
    sel_file_url: Ptr,
    sel_arr_obj: Ptr,
    sel_desc: Ptr,
    sel_attach: Ptr,
    sel_alloc: Ptr,
    sel_init_url: Ptr,
    sel_init_shadow: Ptr,
    sel_auto_mount: Ptr,
    sel_on_disk_cache: Ptr,
    sel_block_size: Ptr,
    sel_command_size: Ptr,
    sel_release: Ptr,
    sel_bsd_name: Ptr,
}

// SAFETY: Objective-C Class and SEL handles resolved from loaded system
// frameworks are immutable process-wide addresses.
#[allow(unsafe_code)]
unsafe impl Send for Di2Runtime {}
#[allow(unsafe_code)]
unsafe impl Sync for Di2Runtime {}

/// `dlopen(path)` of a system library, or what failed.
#[allow(unsafe_code)]
fn open_lib(path: &str) -> Result<Ptr, String> {
    let c = CString::new(path).map_err(|_| path.to_owned())?;
    // SAFETY: `c` is NUL-terminated; a system library handle is never closed.
    let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    (!h.is_null())
        .then_some(h)
        .ok_or_else(|| format!("dlopen {path}"))
}

/// `dlsym(handle, name)`, or what failed.
#[allow(unsafe_code)]
fn sym(handle: Ptr, name: &str) -> Result<Ptr, String> {
    let c = CString::new(name).map_err(|_| name.to_owned())?;
    // SAFETY: `handle` came from `open_lib` and `c` is NUL-terminated.
    let p = unsafe { libc::dlsym(handle, c.as_ptr()) };
    (!p.is_null())
        .then_some(p)
        .ok_or_else(|| format!("dlsym {name}"))
}

#[allow(unsafe_code, clippy::missing_transmute_annotations)]
fn di2_base() -> Result<&'static Di2Base, &'static String> {
    static BASE: OnceLock<Result<Di2Base, String>> = OnceLock::new();
    BASE.get_or_init(|| unsafe {
        let objc = open_lib("/usr/lib/libobjc.A.dylib")?;
        let _ = open_lib("/System/Library/Frameworks/Foundation.framework/Foundation")?;
        let cf = open_lib("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")?;
        let iok = open_lib("/System/Library/Frameworks/IOKit.framework/IOKit")?;
        let da = open_lib("/System/Library/Frameworks/DiskArbitration.framework/DiskArbitration")?;
        let da_volume_path = *sym(da, "kDADiskDescriptionVolumePathKey")?.cast::<CPtr>();
        Ok(Di2Base {
            objc_get_class: std::mem::transmute(sym(objc, "objc_getClass")?),
            object_get_class: std::mem::transmute(sym(objc, "object_getClass")?),
            sel_register: std::mem::transmute(sym(objc, "sel_registerName")?),
            class_responds: std::mem::transmute(sym(objc, "class_respondsToSelector")?),
            objc_msg_send: sym(objc, "objc_msgSend")?.cast_const(),
            pool_push: std::mem::transmute(sym(objc, "objc_autoreleasePoolPush")?),
            pool_pop: std::mem::transmute(sym(objc, "objc_autoreleasePoolPop")?),
            io_service_matching: std::mem::transmute(sym(iok, "IOServiceMatching")?),
            io_get_matching: std::mem::transmute(sym(iok, "IOServiceGetMatchingServices")?),
            io_iter_next: std::mem::transmute(sym(iok, "IOIteratorNext")?),
            io_create_prop: std::mem::transmute(sym(iok, "IORegistryEntryCreateCFProperty")?),
            io_get_parent: std::mem::transmute(sym(iok, "IORegistryEntryGetParentEntry")?),
            io_retain: std::mem::transmute(sym(iok, "IOObjectRetain")?),
            io_release: std::mem::transmute(sym(iok, "IOObjectRelease")?),
            cf_str_create: std::mem::transmute(sym(cf, "CFStringCreateWithCString")?),
            cf_str_get: std::mem::transmute(sym(cf, "CFStringGetCString")?),
            cf_release: std::mem::transmute(sym(cf, "CFRelease")?),
            cf_dict_has: std::mem::transmute(sym(cf, "CFDictionaryContainsKey")?),
            da_session: std::mem::transmute(sym(da, "DASessionCreate")?),
            da_disk: std::mem::transmute(sym(da, "DADiskCreateFromBSDName")?),
            da_describe: std::mem::transmute(sym(da, "DADiskCopyDescription")?),
            da_volume_path,
        })
    })
    .as_ref()
}

fn ensure_di2_framework() -> Result<(), &'static String> {
    static DI2_LIB: OnceLock<Result<(), String>> = OnceLock::new();
    DI2_LIB
        .get_or_init(|| open_lib(DISKIMAGES2_PATH).map(|_| ()))
        .as_ref()
        .copied()
}

#[allow(unsafe_code)]
fn verify_requirements(
    base: &Di2Base,
    requirements: &[ObjcClassRequirement<'_>],
) -> Result<(), Di2Missing> {
    for req in requirements {
        let Ok(c_class) = CString::new(req.class) else {
            return Err(Di2Missing::Class {
                class: req.class.to_owned(),
            });
        };
        // SAFETY: `c_class` is NUL-terminated; `objc_getClass` returns a Class or NULL.
        let cls = unsafe { (base.objc_get_class)(c_class.as_ptr()) };
        if cls.is_null() {
            return Err(Di2Missing::Class {
                class: req.class.to_owned(),
            });
        }
        let mut meta: Ptr = std::ptr::null_mut();
        for &(kind, selector) in req.methods {
            let target_cls = match kind {
                ObjcMethodKind::Class => {
                    if meta.is_null() {
                        // SAFETY: `cls` is a non-null Objective-C Class object.
                        meta = unsafe { (base.object_get_class)(cls) };
                        if meta.is_null() {
                            return Err(Di2Missing::Class {
                                class: req.class.to_owned(),
                            });
                        }
                    }
                    meta
                }
                ObjcMethodKind::Instance => cls,
            };
            let Ok(c_sel) = CString::new(selector) else {
                return Err(Di2Missing::Method {
                    class: req.class.to_owned(),
                    kind,
                    selector: selector.to_owned(),
                });
            };
            // SAFETY: `c_sel` is NUL-terminated and `target_cls` is non-null.
            // `class_respondsToSelector` inspects the method list in C without throwing.
            let ok = unsafe {
                let sel = (base.sel_register)(c_sel.as_ptr());
                !sel.is_null() && (base.class_responds)(target_cls, sel) != 0
            };
            if !ok {
                return Err(Di2Missing::Method {
                    class: req.class.to_owned(),
                    kind,
                    selector: selector.to_owned(),
                });
            }
        }
    }
    Ok(())
}

#[allow(unsafe_code)]
fn di2_runtime() -> Result<&'static Di2Runtime, &'static Di2Missing> {
    static RUNTIME: OnceLock<Result<Di2Runtime, Di2Missing>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            let base = di2_base().map_err(|e| Di2Missing::Runtime(e.clone()))?;
            ensure_di2_framework().map_err(|e| Di2Missing::Runtime(e.clone()))?;
            verify_requirements(base, DI2_REQUIRED_CLASSES)?;
            // SAFETY: `verify_requirements` just proved every class and selector exists.
            unsafe {
                let cls = |name: &std::ffi::CStr| (base.objc_get_class)(name.as_ptr());
                let sel = |name: &std::ffi::CStr| (base.sel_register)(name.as_ptr());
                Ok(Di2Runtime {
                    base,
                    cls_ns_string: cls(c"NSString"),
                    cls_ns_url: cls(c"NSURL"),
                    cls_ns_array: cls(c"NSArray"),
                    cls_di2: cls(c"DiskImages2"),
                    cls_params: cls(c"DIAttachParams"),
                    sel_str_utf8: sel(c"stringWithUTF8String:"),
                    sel_utf8: sel(c"UTF8String"),
                    sel_url_str: sel(c"URLWithString:"),
                    sel_file_url: sel(c"fileURLWithPath:"),
                    sel_arr_obj: sel(c"arrayWithObject:"),
                    sel_desc: sel(c"description"),
                    sel_attach: sel(c"attachWithParams:handle:error:"),
                    sel_alloc: sel(c"alloc"),
                    sel_init_url: sel(c"initWithURL:error:"),
                    sel_init_shadow: sel(c"initWithURL:shadowURLs:error:"),
                    sel_auto_mount: sel(c"setAutoMount:"),
                    sel_on_disk_cache: sel(c"setOnDiskCache:"),
                    sel_block_size: sel(c"setBlockSize:"),
                    sel_command_size: sel(c"setCommandSize:"),
                    sel_release: sel(c"release"),
                    sel_bsd_name: sel(c"BSDName"),
                })
            }
        })
        .as_ref()
}

/// Checks once (and caches process-wide) whether `DiskImages2.framework` and
/// every class and Objective-C selector required by [`di2_attach`] are available.
pub fn di2_support() -> Di2Support {
    match di2_runtime() {
        Ok(_) => Di2Support::Supported,
        Err(missing) => Di2Support::Unsupported(missing.clone()),
    }
}

/// Checks whether `DiskImages2.framework` loads and implements every class and
/// Objective-C selector in `requirements` without invoking `objc_msgSend`.
pub fn di2_support_for(requirements: &[ObjcClassRequirement<'_>]) -> Di2Support {
    let base = match di2_base() {
        Ok(base) => base,
        Err(err) => return Di2Support::Unsupported(Di2Missing::Runtime(err.clone())),
    };
    if let Err(err) = ensure_di2_framework() {
        return Di2Support::Unsupported(Di2Missing::Runtime(err.clone()));
    }
    match verify_requirements(base, requirements) {
        Ok(()) => Di2Support::Supported,
        Err(missing) => Di2Support::Unsupported(missing),
    }
}

#[allow(unsafe_code)]
#[inline]
unsafe fn obj_responds(s: &Di2Base, obj: Ptr, sel: Ptr) -> bool {
    let cls = (s.object_get_class)(obj);
    !cls.is_null() && (s.class_responds)(cls, sel) != 0
}

/// Attaches a local disk image path or `http://` URL via in-process
/// `DiskImages2.framework` (`autoMount = NO`) with optional local shadow file.
/// When `find_apfs_volume` is true, also resolves the synthesized APFS volume
/// device via IOKit (`~1-3 ms`), returning `(whole_dev, Some(vol_dev))`.
#[allow(unsafe_code, clippy::missing_transmute_annotations)]
pub fn di2_attach(
    target: &str,
    shadow: Option<&Path>,
    find_apfs_volume: bool,
) -> io::Result<(String, Option<String>)> {
    let rt = di2_runtime()
        .map_err(|missing| io::Error::new(io::ErrorKind::Unsupported, missing.to_string()))?;
    let c_target = CString::new(target)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "target contains NUL"))?;
    let c_shadow = shadow.map(cpath).transpose()?;

    // SAFETY: All Objective-C classes, selectors, and signatures were verified by
    // `di2_runtime()` and match macOS DiskImages2.framework / Foundation ABI.
    let whole_bsd = unsafe {
        let s = rt.base;
        let pool = (s.pool_push)();
        let m0: unsafe extern "C" fn(Ptr, Ptr) -> Ptr = std::mem::transmute(s.objc_msg_send);
        let m1: unsafe extern "C" fn(Ptr, Ptr, Ptr) -> Ptr = std::mem::transmute(s.objc_msg_send);
        let m1c: unsafe extern "C" fn(Ptr, Ptr, *const libc::c_char) -> Ptr =
            std::mem::transmute(s.objc_msg_send);
        let mb: unsafe extern "C" fn(Ptr, Ptr, i8) = std::mem::transmute(s.objc_msg_send);
        let mu64: unsafe extern "C" fn(Ptr, Ptr, u64) = std::mem::transmute(s.objc_msg_send);
        let mv: unsafe extern "C" fn(Ptr, Ptr) = std::mem::transmute(s.objc_msg_send);
        let mi2: unsafe extern "C" fn(Ptr, Ptr, Ptr, *mut Ptr) -> Ptr =
            std::mem::transmute(s.objc_msg_send);
        let mi3: unsafe extern "C" fn(Ptr, Ptr, Ptr, Ptr, *mut Ptr) -> Ptr =
            std::mem::transmute(s.objc_msg_send);
        let matt: unsafe extern "C" fn(Ptr, Ptr, Ptr, *mut Ptr, *mut Ptr) -> i8 =
            std::mem::transmute(s.objc_msg_send);
        let mutf: unsafe extern "C" fn(Ptr, Ptr) -> *const libc::c_char =
            std::mem::transmute(s.objc_msg_send);

        let res = (|| -> io::Result<String> {
            let t_ns = m1c(rt.cls_ns_string, rt.sel_str_utf8, c_target.as_ptr());
            let url = if target.starts_with("http://") || target.starts_with("https://") {
                m1(rt.cls_ns_url, rt.sel_url_str, t_ns)
            } else {
                m1(rt.cls_ns_url, rt.sel_file_url, t_ns)
            };
            if url.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid image URL",
                ));
            }
            let (mut err, mut handle) = (std::ptr::null_mut(), std::ptr::null_mut());
            let alloc = m0(rt.cls_params, rt.sel_alloc);
            let params = if let Some(ref sh) = c_shadow {
                let sh_ns = m1c(rt.cls_ns_string, rt.sel_str_utf8, sh.as_ptr());
                let sh_url = m1(rt.cls_ns_url, rt.sel_file_url, sh_ns);
                if sh_url.is_null() {
                    if !alloc.is_null() {
                        mv(alloc, rt.sel_release);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid shadow URL",
                    ));
                }
                let arr = m1(rt.cls_ns_array, rt.sel_arr_obj, sh_url);
                mi3(alloc, rt.sel_init_shadow, url, arr, &mut err)
            } else {
                mi2(alloc, rt.sel_init_url, url, &mut err)
            };
            if params.is_null() {
                return Err(io::Error::other(ns_err_text(err, rt, m0, mutf)));
            }
            mb(params, rt.sel_auto_mount, 0);
            mb(params, rt.sel_on_disk_cache, 0);
            if target.starts_with("http://") || target.starts_with("https://") {
                mu64(params, rt.sel_block_size, 4096);
                mu64(params, rt.sel_command_size, 4 * 1024 * 1024);
            }
            let ok = matt(rt.cls_di2, rt.sel_attach, params, &mut handle, &mut err);
            mv(params, rt.sel_release);
            if ok == 0 || handle.is_null() {
                return Err(io::Error::other(ns_err_text(err, rt, m0, mutf)));
            }
            if !obj_responds(s, handle, rt.sel_bsd_name) {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "DiskImages2 class DIDeviceHandle lacks selector -[DIDeviceHandle BSDName]",
                ));
            }
            let bsd = m0(handle, rt.sel_bsd_name);
            let ptr = if bsd.is_null() || !obj_responds(s, bsd, rt.sel_utf8) {
                std::ptr::null()
            } else {
                mutf(bsd, rt.sel_utf8)
            };
            if ptr.is_null() {
                return Err(io::Error::other("DiskImages2 returned nil BSDName"));
            }
            Ok(std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned())
        })();
        (s.pool_pop)(pool);
        res
    }?;

    let whole_dev = format!("/dev/{whole_bsd}");
    if !find_apfs_volume {
        return Ok((whole_dev, None));
    }
    match iokit_find_apfs_volume(rt.base, &whole_bsd) {
        Some(vol_bsd) => Ok((whole_dev, Some(format!("/dev/{vol_bsd}")))),
        None => {
            let _ = super::darwin_eject::eject_disk(&whole_dev);
            Err(io::Error::other(format!(
                "IOKit found no APFS volume for {whole_dev}"
            )))
        }
    }
}

#[allow(unsafe_code)]
unsafe fn ns_err_text(
    err: Ptr,
    rt: &Di2Runtime,
    m0: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    mutf: unsafe extern "C" fn(Ptr, Ptr) -> *const libc::c_char,
) -> String {
    let desc = if err.is_null() || !obj_responds(rt.base, err, rt.sel_desc) {
        std::ptr::null_mut()
    } else {
        m0(err, rt.sel_desc)
    };
    let ptr = if desc.is_null() || !obj_responds(rt.base, desc, rt.sel_utf8) {
        std::ptr::null()
    } else {
        mutf(desc, rt.sel_utf8)
    };
    if ptr.is_null() {
        "DiskImages2 attach failed".to_owned()
    } else {
        std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
    }
}

#[allow(unsafe_code)]
fn iokit_find_apfs_volume(s: &Di2Base, whole_bsd: &str) -> Option<String> {
    const UTF8: u32 = 0x0800_0100;
    // SAFETY: IOKit / CoreFoundation handles are retained and released in pairs.
    unsafe {
        let key = (s.cf_str_create)(std::ptr::null(), c"BSD Name".as_ptr(), UTF8);
        if key.is_null() {
            return None;
        }
        let mut found = None;
        for attempt in 0..2000u32 {
            let matching = (s.io_service_matching)(c"AppleAPFSVolume".as_ptr());
            let mut iter: u32 = 0;
            if !matching.is_null() && (s.io_get_matching)(0, matching, &mut iter) == 0 {
                loop {
                    let vol = (s.io_iter_next)(iter);
                    if vol == 0 {
                        break;
                    }
                    if io_within(s, vol, key, whole_bsd) {
                        found = io_bsd_name(s, vol, key);
                    }
                    (s.io_release)(vol);
                    if found.is_some() {
                        break;
                    }
                }
                (s.io_release)(iter);
            }
            if found.is_some() {
                break;
            }
            let wait = if attempt < 25 {
                std::time::Duration::from_micros(200)
            } else {
                std::time::Duration::from_millis(1)
            };
            std::thread::sleep(wait);
        }
        (s.cf_release)(key);
        found
    }
}

/// Whether registry entry `entry` is the media named `whole_bsd` or sits
/// below it (up to 12 `IOService` parents).
#[allow(unsafe_code)]
unsafe fn io_within(s: &Di2Base, entry: u32, key: CPtr, whole_bsd: &str) -> bool {
    let (mut cur, mut matched) = (entry, false);
    (s.io_retain)(cur);
    for _ in 0..12 {
        if io_bsd_name(s, cur, key).as_deref() == Some(whole_bsd) {
            matched = true;
            break;
        }
        let mut parent: u32 = 0;
        if (s.io_get_parent)(cur, c"IOService".as_ptr(), &mut parent) != 0 {
            break;
        }
        (s.io_release)(cur);
        cur = parent;
    }
    (s.io_release)(cur);
    matched
}

/// BSD names of the media `whole_bsd` and every media below it (its APFS
/// container and volumes), read once from the I/O Registry.
#[allow(unsafe_code)]
pub(super) fn media_within(whole_bsd: &str) -> io::Result<Vec<String>> {
    let s = di2_base().map_err(|e| io::Error::other(e.clone()))?;
    let mut names = vec![whole_bsd.to_owned()];
    // SAFETY: IOKit / CoreFoundation handles are retained and released in
    // pairs; `IOServiceGetMatchingServices` consumes `matching`.
    unsafe {
        let key = (s.cf_str_create)(std::ptr::null(), c"BSD Name".as_ptr(), 0x0800_0100);
        let matching = (s.io_service_matching)(c"IOMedia".as_ptr());
        let mut iter: u32 = 0;
        let listed = !key.is_null()
            && !matching.is_null()
            && (s.io_get_matching)(0, matching, &mut iter) == 0;
        if listed {
            loop {
                let media = (s.io_iter_next)(iter);
                if media == 0 {
                    break;
                }
                if let Some(name) = io_within(s, media, key, whole_bsd)
                    .then(|| io_bsd_name(s, media, key))
                    .flatten()
                    .filter(|name| !names.contains(name))
                {
                    names.push(name);
                }
                (s.io_release)(media);
            }
            (s.io_release)(iter);
        }
        if !key.is_null() {
            (s.cf_release)(key);
        }
        if !listed {
            return Err(io::Error::other("IOKit listed no IOMedia"));
        }
    }
    Ok(names)
}

/// Whether `diskarbitrationd` still records a mounted volume path
/// (`kDADiskDescriptionVolumePathKey`) for any of the media `names`.
#[allow(unsafe_code)]
pub(super) fn da_any_mounted(names: &[String]) -> io::Result<bool> {
    let s = di2_base().map_err(|e| io::Error::other(e.clone()))?;
    // SAFETY: a NULL allocator is the default; every DiskArbitration object
    // created here is released once before returning.
    unsafe {
        let session = (s.da_session)(std::ptr::null());
        if session.is_null() {
            return Err(io::Error::other("DASessionCreate failed"));
        }
        let mut mounted = false;
        for name in names {
            let Ok(c_name) = CString::new(name.as_str()) else {
                continue;
            };
            let disk = (s.da_disk)(std::ptr::null(), session, c_name.as_ptr());
            if disk.is_null() {
                continue;
            }
            let desc = (s.da_describe)(disk);
            if !desc.is_null() {
                mounted |= (s.cf_dict_has)(desc, s.da_volume_path) != 0;
                (s.cf_release)(desc);
            }
            (s.cf_release)(disk);
            if mounted {
                break;
            }
        }
        (s.cf_release)(session);
        Ok(mounted)
    }
}

#[allow(unsafe_code)]
unsafe fn io_bsd_name(s: &Di2Base, entry: u32, key: CPtr) -> Option<String> {
    let prop = (s.io_create_prop)(entry, key, std::ptr::null(), 0);
    if prop.is_null() {
        return None;
    }
    let mut buf = [0u8; 64];
    let ok = (s.cf_str_get)(
        prop,
        buf.as_mut_ptr().cast(),
        buf.len() as isize,
        0x0800_0100,
    );
    (s.cf_release)(prop);
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end]).ok().map(str::to_owned)
}
