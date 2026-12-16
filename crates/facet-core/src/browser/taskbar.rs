use crate::logger::Logger;

#[derive(Debug, Clone)]
pub struct WindowIdentityTarget {
    pub pid: u32,
    pub app_id: String,
    pub icon: String,
    pub name: String,
    pub command: String,
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use windows_sys::core::{GUID, HRESULT, PWSTR};
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoTaskMemAlloc, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Shell::PropertiesSystem::{
        SHGetPropertyStoreForWindow, PROPERTYKEY,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DestroyIcon, DispatchMessageW, EnumWindows, GetAncestor, GetClassNameW, GetMessageW,
        GetWindow, GetWindowThreadProcessId, IsWindow, IsWindowVisible, LoadImageW,
        PostMessageW, PostThreadMessageW, SetTimer, TranslateMessage, GA_ROOT, GW_OWNER,
        IMAGE_ICON, LR_LOADFROMFILE, MSG, WM_APP, WM_QUIT, WM_SETICON, WM_TIMER,
    };

    const EVENT_OBJECT_CREATE: u32 = 0x8000;
    const EVENT_OBJECT_SHOW: u32 = 0x8002;
    const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;
    const OBJID_WINDOW: i32 = 0;
    const CHILDID_SELF: i32 = 0;

    const VT_BOOL: u16 = 11;
    const VT_LPWSTR: u16 = 31;

    const RELAUNCH_COMMAND_PID: u32 = 2;
    const RELAUNCH_ICON_RESOURCE_PID: u32 = 3;
    const RELAUNCH_DISPLAY_NAME_PID: u32 = 4;
    const APP_ID_PID: u32 = 5;
    const PREVENT_PINNING_PID: u32 = 9;

    const PKEY_APP_USER_MODEL_FMTID: GUID = GUID {
        data1: 0x9F4C_2855,
        data2: 0x9F79,
        data3: 0x4B39,
        data4: [0xA8, 0xD0, 0xE1, 0xD4, 0x2D, 0xE1, 0xD5, 0xF3],
    };

    const IID_IPROPERTYSTORE: GUID = GUID {
        data1: 0x886D_8EEB,
        data2: 0x8CF2,
        data3: 0x4446,
        data4: [0x8D, 0x02, 0xCD, 0xBA, 0x1D, 0xBD, 0xCF, 0x99],
    };

    type WinEventProc = Option<
        unsafe extern "system" fn(
            h_win_event_hook: isize,
            event: u32,
            hwnd: HWND,
            id_object: i32,
            id_child: i32,
            id_event_thread: u32,
            dwms_event_time: u32,
        ),
    >;

    #[link(name = "user32")]
    extern "system" {
        fn SetWinEventHook(
            event_min: u32,
            event_max: u32,
            hmod_win_event_proc: isize,
            pfn_win_event_proc: WinEventProc,
            id_process: u32,
            id_thread: u32,
            dw_flags: u32,
        ) -> isize;
        fn UnhookWinEvent(h_win_event_hook: isize) -> BOOL;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn PropVariantClear(pvar: *mut PropVariant) -> HRESULT;
    }

    #[repr(C)]
    struct PropVariant {
        vt: u16,
        w_reserved1: u16,
        w_reserved2: u16,
        w_reserved3: u16,
        data: [u64; 2],
    }

    impl PropVariant {
        fn zeroed() -> Self {
            Self {
                vt: 0,
                w_reserved1: 0,
                w_reserved2: 0,
                w_reserved3: 0,
                data: [0, 0],
            }
        }
    }

    #[repr(C)]
    struct IPropertyStoreVtbl {
        query_interface: unsafe extern "system" fn(
            *mut IPropertyStore,
            *const GUID,
            *mut *mut core::ffi::c_void,
        ) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut IPropertyStore) -> u32,
        release: unsafe extern "system" fn(*mut IPropertyStore) -> u32,
        get_count: unsafe extern "system" fn(*mut IPropertyStore, *mut u32) -> HRESULT,
        get_at: unsafe extern "system" fn(*mut IPropertyStore, u32, *mut PROPERTYKEY) -> HRESULT,
        get_value: unsafe extern "system" fn(
            *mut IPropertyStore,
            *const PROPERTYKEY,
            *mut PropVariant,
        ) -> HRESULT,
        set_value: unsafe extern "system" fn(
            *mut IPropertyStore,
            *const PROPERTYKEY,
            *const PropVariant,
        ) -> HRESULT,
        commit: unsafe extern "system" fn(*mut IPropertyStore) -> HRESULT,
    }

    #[repr(C)]
    struct IPropertyStore {
        vtbl: *const IPropertyStoreVtbl,
    }

    enum Command {
        Track(WindowIdentityTarget),
        Rename { pid: u32, name: String },
        Untrack { pid: u32 },
        Shutdown,
    }

    struct TargetEntry {
        target: WindowIdentityTarget,
        big_icon: isize,
        small_icon: isize,
        tagged: HashSet<isize>,
    }

    impl TargetEntry {
        fn release_icons(&mut self) {
            if self.big_icon != 0 {
                unsafe { DestroyIcon(self.big_icon as _) };
                self.big_icon = 0;
            }
            if self.small_icon != 0 {
                unsafe { DestroyIcon(self.small_icon as _) };
                self.small_icon = 0;
            }
        }
    }

    impl Drop for TargetEntry {
        fn drop(&mut self) {
            self.release_icons();
        }
    }

    struct StaState {
        targets: HashMap<u32, TargetEntry>,
    }

    thread_local! {
        static STA_STATE: RefCell<Option<StaState>> = const { RefCell::new(None) };
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn is_browser_window(hwnd: HWND) -> bool {
        unsafe {
            if GetWindow(hwnd, GW_OWNER) != 0 as HWND || GetAncestor(hwnd, GA_ROOT) != hwnd {
                return false;
            }
            let mut buf = [0u16; 64];
            let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if len <= 0 {
                return false;
            }
            String::from_utf16_lossy(&buf[..len as usize]) == "Chrome_WidgetWin_1"
        }
    }

    fn pkey(pid: u32) -> PROPERTYKEY {
        PROPERTYKEY {
            fmtid: PKEY_APP_USER_MODEL_FMTID,
            pid,
        }
    }

    unsafe fn set_prop_string(store: *mut IPropertyStore, prop_id: u32, text: &str) -> bool {
        let wide = to_wide(text);
        let byte_len = wide.len() * core::mem::size_of::<u16>();
        let ptr = CoTaskMemAlloc(byte_len) as PWSTR;
        if ptr.is_null() {
            return false;
        }
        core::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let mut pv = PropVariant::zeroed();
        pv.vt = VT_LPWSTR;
        pv.data[0] = ptr as usize as u64;
        let key = pkey(prop_id);
        let hr = ((*(*store).vtbl).set_value)(store, &key, &pv);
        PropVariantClear(&mut pv);
        hr == 0
    }

    unsafe fn set_prop_bool(store: *mut IPropertyStore, prop_id: u32, val: bool) -> bool {
        let mut pv = PropVariant::zeroed();
        pv.vt = VT_BOOL;
        pv.data[0] = if val { 0xFFFFu16 as u64 } else { 0 };
        let key = pkey(prop_id);
        let hr = ((*(*store).vtbl).set_value)(store, &key, &pv);
        hr == 0
    }

    fn has_identity(hwnd: HWND, app_id: &str) -> bool {
        unsafe {
            let mut raw_store: *mut core::ffi::c_void = core::ptr::null_mut();
            if SHGetPropertyStoreForWindow(hwnd, &IID_IPROPERTYSTORE, &mut raw_store) != 0
                || raw_store.is_null()
            {
                return false;
            }
            let store = raw_store as *mut IPropertyStore;
            let key = pkey(APP_ID_PID);
            let mut pv = PropVariant::zeroed();
            let hr = ((*(*store).vtbl).get_value)(store, &key, &mut pv);
            let matches = if hr == 0 && pv.vt == VT_LPWSTR && pv.data[0] != 0 {
                let ptr = pv.data[0] as usize as *const u16;
                let mut len = 0usize;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                let s = String::from_utf16_lossy(core::slice::from_raw_parts(ptr, len));
                s == app_id
            } else {
                false
            };
            PropVariantClear(&mut pv);
            ((*(*store).vtbl).release)(store);
            matches
        }
    }

    fn tag_window(hwnd: HWND, entry: &mut TargetEntry) -> bool {
        unsafe {
            let mut raw_store: *mut core::ffi::c_void = core::ptr::null_mut();
            if SHGetPropertyStoreForWindow(hwnd, &IID_IPROPERTYSTORE, &mut raw_store) != 0
                || raw_store.is_null()
            {
                return false;
            }
            let store = raw_store as *mut IPropertyStore;
            let icon_res = format!("{},0", entry.target.icon);
            let ok = set_prop_string(store, APP_ID_PID, &entry.target.app_id)
                && set_prop_string(store, RELAUNCH_ICON_RESOURCE_PID, &icon_res)
                && set_prop_string(store, RELAUNCH_COMMAND_PID, &entry.target.command)
                && set_prop_string(store, RELAUNCH_DISPLAY_NAME_PID, &entry.target.name)
                && set_prop_bool(store, PREVENT_PINNING_PID, true)
                && ((*(*store).vtbl).commit)(store) == 0;
            ((*(*store).vtbl).release)(store);

            if !ok {
                return false;
            }

            let icon_wide = to_wide(&entry.target.icon);
            if entry.big_icon == 0 {
                entry.big_icon =
                    LoadImageW(0 as _, icon_wide.as_ptr(), IMAGE_ICON, 32, 32, LR_LOADFROMFILE)
                        as isize;
            }
            if entry.small_icon == 0 {
                entry.small_icon =
                    LoadImageW(0 as _, icon_wide.as_ptr(), IMAGE_ICON, 16, 16, LR_LOADFROMFILE)
                        as isize;
            }
            if entry.big_icon != 0 {
                PostMessageW(hwnd, WM_SETICON, 1 as WPARAM, entry.big_icon as LPARAM);
            }
            if entry.small_icon != 0 {
                PostMessageW(hwnd, WM_SETICON, 0 as WPARAM, entry.small_icon as LPARAM);
            }
            true
        }
    }

    unsafe extern "system" fn on_win_event(
        _hook: isize,
        event: u32,
        hwnd: HWND,
        id_object: i32,
        id_child: i32,
        _thread: u32,
        _time: u32,
    ) {
        if id_object != OBJID_WINDOW || id_child != CHILDID_SELF || hwnd == 0 as HWND {
            return;
        }
        STA_STATE.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(state) = borrow.as_mut() else {
                return;
            };
            if state.targets.is_empty() {
                return;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            let Some(entry) = state.targets.get_mut(&pid) else {
                return;
            };
            if !is_browser_window(hwnd) {
                return;
            }
            let hwnd_key = hwnd as isize;
            if event == EVENT_OBJECT_CREATE {
                tag_window(hwnd, entry);
            } else if event == EVENT_OBJECT_SHOW {
                if entry.tagged.contains(&hwnd_key) && has_identity(hwnd, &entry.target.app_id) {
                    return;
                }
                if tag_window(hwnd, entry) {
                    entry.tagged.insert(hwnd_key);
                }
            }
        });
    }

    unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd) == 0 || GetWindow(hwnd, GW_OWNER) != 0 as HWND {
            return 1;
        }
        let mut buf = [0u16; 64];
        let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 && String::from_utf16_lossy(&buf[..len as usize]) == "Chrome_WidgetWin_1" {
            let list = &mut *(lparam as *mut Vec<HWND>);
            list.push(hwnd);
        }
        1
    }

    fn scan_windows() {
        STA_STATE.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(state) = borrow.as_mut() else {
                return;
            };
            if state.targets.is_empty() {
                return;
            }
            let mut windows: Vec<HWND> = Vec::new();
            unsafe {
                EnumWindows(Some(enum_windows_cb), &mut windows as *mut Vec<HWND> as LPARAM);
            }
            for hwnd in windows {
                let mut pid: u32 = 0;
                unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
                let Some(entry) = state.targets.get_mut(&pid) else {
                    continue;
                };
                let key = hwnd as isize;
                if entry.tagged.contains(&key) && has_identity(hwnd, &entry.target.app_id) {
                    continue;
                }
                if tag_window(hwnd, entry) {
                    entry.tagged.insert(key);
                }
            }
            for entry in state.targets.values_mut() {
                entry.tagged.retain(|&h| unsafe { IsWindow(h as HWND) != 0 });
            }
        });
    }

    fn process_commands(queue: &Mutex<VecDeque<Command>>) -> (bool, bool) {
        let mut changed = false;
        let mut shutdown = false;
        loop {
            let cmd = {
                let Ok(mut guard) = queue.lock() else {
                    return (changed, true);
                };
                guard.pop_front()
            };
            let Some(cmd) = cmd else {
                break;
            };
            STA_STATE.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let Some(state) = borrow.as_mut() else {
                    return;
                };
                match cmd {
                    Command::Track(target) => {
                        state.targets.insert(
                            target.pid,
                            TargetEntry {
                                target,
                                big_icon: 0,
                                small_icon: 0,
                                tagged: HashSet::new(),
                            },
                        );
                        changed = true;
                    }
                    Command::Rename { pid, name } => {
                        if let Some(entry) = state.targets.get_mut(&pid) {
                            entry.target.name = name;
                            entry.tagged.clear();
                            changed = true;
                        }
                    }
                    Command::Untrack { pid } => {
                        state.targets.remove(&pid);
                    }
                    Command::Shutdown => {
                        state.targets.clear();
                        shutdown = true;
                    }
                }
            });
        }
        (changed, shutdown)
    }

    pub struct WindowIdentity {
        logger: Logger,
        queue: Arc<Mutex<VecDeque<Command>>>,
        thread_id: Arc<AtomicU32>,
        started: AtomicBool,
        closed: AtomicBool,
        handle: Mutex<Option<JoinHandle<()>>>,
    }

    impl WindowIdentity {
        pub fn new(logger: Logger) -> Self {
            Self {
                logger,
                queue: Arc::new(Mutex::new(VecDeque::new())),
                thread_id: Arc::new(AtomicU32::new(0)),
                started: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                handle: Mutex::new(None),
            }
        }

        pub fn enabled(&self) -> bool {
            true
        }

        pub fn warm(&self) {
            if !self.closed.load(Ordering::Acquire) {
                self.ensure_thread();
            }
        }

        pub fn track(&self, target: WindowIdentityTarget) {
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            self.ensure_thread();
            self.push(Command::Track(target));
        }

        pub fn rename(&self, pid: u32, name: String) {
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            self.push(Command::Rename { pid, name });
        }

        pub fn untrack(&self, pid: u32) {
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            self.push(Command::Untrack { pid });
        }

        pub fn close(&self) {
            if self.closed.swap(true, Ordering::AcqRel) {
                return;
            }
            self.push(Command::Shutdown);
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
            }
            if let Ok(mut guard) = self.handle.lock() {
                if let Some(h) = guard.take() {
                    let _ = h.join();
                }
            }
        }

        fn push(&self, cmd: Command) {
            if let Ok(mut q) = self.queue.lock() {
                q.push_back(cmd);
            }
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                unsafe { PostThreadMessageW(tid, WM_APP, 0, 0) };
            }
        }

        fn ensure_thread(&self) {
            if self.started.swap(true, Ordering::AcqRel) {
                return;
            }
            let queue = self.queue.clone();
            let thread_id = self.thread_id.clone();
            let logger = self.logger.clone();
            let join = std::thread::Builder::new()
                .name("facet-taskbar-sta".to_string())
                .spawn(move || unsafe {
                    let _ = CoInitializeEx(core::ptr::null(), COINIT_APARTMENTTHREADED as u32);
                    let tid = GetCurrentThreadId();
                    thread_id.store(tid, Ordering::Release);

                    STA_STATE.with(|cell| {
                        *cell.borrow_mut() = Some(StaState {
                            targets: HashMap::new(),
                        });
                    });

                    let hook = SetWinEventHook(
                        EVENT_OBJECT_CREATE,
                        EVENT_OBJECT_SHOW,
                        0,
                        Some(on_win_event),
                        0,
                        0,
                        WINEVENT_SKIPOWNPROCESS,
                    );
                    if hook == 0 {
                        logger.warn("SetWinEventHook falhou; apenas varredura periódica marcará as janelas");
                    }
                    SetTimer(0 as HWND, 0, 1000, None);
                    // Drain any commands queued before thread_id was published.
                    let (changed, shutdown) = process_commands(&queue);
                    if changed {
                        scan_windows();
                    }
                    if !shutdown {
                        let mut msg: MSG = core::mem::zeroed();
                        while GetMessageW(&mut msg, 0 as HWND, 0, 0) > 0 {
                            if msg.hwnd == 0 as HWND && msg.message == WM_APP {
                                let (ch, stop) = process_commands(&queue);
                                if stop {
                                    break;
                                }
                                if ch {
                                    scan_windows();
                                }
                            } else if msg.hwnd == 0 as HWND && msg.message == WM_TIMER {
                                scan_windows();
                            } else {
                                TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                        }
                    }

                    if hook != 0 {
                        UnhookWinEvent(hook);
                    }
                    STA_STATE.with(|cell| {
                        *cell.borrow_mut() = None;
                    });
                    CoUninitialize();
                });

            if let Ok(h) = join {
                if let Ok(mut guard) = self.handle.lock() {
                    *guard = Some(h);
                }
            }
        }
    }

    impl Drop for WindowIdentity {
        fn drop(&mut self) {
            self.close();
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::*;

    /// On Linux, window grouping uses `--class=facet-profile-<serial>` passed by the launcher,
    /// so `WindowIdentity` is a clean runtime no-op.
    pub struct WindowIdentity;

    impl WindowIdentity {
        pub fn new(_logger: Logger) -> Self {
            Self
        }

        pub fn enabled(&self) -> bool {
            false
        }

        pub fn warm(&self) {}

        pub fn track(&self, _target: WindowIdentityTarget) {}

        pub fn rename(&self, _pid: u32, _name: String) {}

        pub fn untrack(&self, _pid: u32) {}

        pub fn close(&self) {}
    }
}

pub use imp::WindowIdentity;
