//! Input stays with AppKit. Only the host may supply a render target and
//! commit the encoded command buffer. All entry points are main-thread only.
use super::*;
use std::cell::RefCell;
use std::collections::HashMap;

#[derive(Default)]
struct Host {
    wake: Option<extern "C" fn(i64)>,
    id: i64,
    target: *mut c_void,
    command: *mut c_void,
}

thread_local! {
    static NEXT: Cell<bool> = const { Cell::new(true) };
    static HOSTS: RefCell<HashMap<usize, Host>> = RefCell::new(HashMap::new());
}

#[unsafe(no_mangle)]
pub extern "C" fn venire_skwir_next_target(host_target: bool) {
    NEXT.with(|mode| mode.set(host_target));
}

pub(super) fn take_mode() -> bool {
    NEXT.with(|mode| mode.replace(true))
}

pub(super) fn wake(key: usize) {
    let callback = HOSTS.with(|hosts| {
        hosts
            .borrow()
            .get(&key)
            .and_then(|host| Some((host.wake?, host.id)))
    });
    if let Some((request, id)) = callback {
        request(id);
    }
}

pub(super) fn forget(key: usize) {
    // At process exit the embedded app may still own windows after the
    // thread-local registry was destroyed. There is then nothing to remove.
    let _ = HOSTS.try_with(|hosts| hosts.borrow_mut().remove(&key));
}

pub(super) fn draw(state: &mut MacWindowState, scene: &gpui::Scene) {
    let key = state.native_view.as_ptr() as usize;
    let target = HOSTS.with(|hosts| {
        hosts
            .borrow_mut()
            .get_mut(&key)
            .map(|h| mem::take(&mut h.target))
    });
    if let Some(target) = target.filter(|p| !p.is_null()) {
        // SAFETY: Swift retains both the CVMetalTexture and the pixel buffer
        // for the entire submission, including asynchronous GPU completion.
        let command = unsafe { state.renderer.encode_host_frame(scene, target) };
        HOSTS.with(|hosts| {
            if let Some(h) = hosts.borrow_mut().get_mut(&key) {
                h.command = command;
            }
        });
    }
}

/// # Safety
/// The view must be the live GPUIView returned by this library. A null
/// callback disarms future frame requests before detaching the input view.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn venire_skwir_bind(
    view: *mut c_void,
    id: i64,
    wake: Option<extern "C" fn(i64)>,
) {
    HOSTS.with(|hosts| {
        hosts.borrow_mut().insert(
            view as usize,
            Host {
                id,
                wake,
                ..Default::default()
            },
        );
    });
}

/// # Safety
/// The host retains a valid BGRA8 MTLTexture for the call. A non-null
/// command buffer transfers +1 ownership and must be committed by the host.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn venire_skwir_frame(
    view: *mut c_void,
    target: *mut c_void,
    force: bool,
) -> *mut c_void {
    let key = view as usize;
    if !HOSTS.with(|hosts| hosts.borrow().contains_key(&key)) {
        return ptr::null_mut();
    }
    let state = unsafe { get_window_state(&*view.cast::<AnyObject>()) };
    let Some(mut callback) = state.lock().request_frame_callback.take() else {
        return ptr::null_mut();
    };
    HOSTS.with(|hosts| hosts.borrow_mut().get_mut(&key).unwrap().target = target);
    callback(RequestFrameOptions {
        force_render: force,
        require_presentation: force,
        ..Default::default()
    });
    state.lock().request_frame_callback = Some(callback);
    HOSTS.with(|hosts| {
        let mut hosts = hosts.borrow_mut();
        let host = hosts.get_mut(&key).unwrap();
        host.target = ptr::null_mut();
        mem::take(&mut host.command)
    })
}
