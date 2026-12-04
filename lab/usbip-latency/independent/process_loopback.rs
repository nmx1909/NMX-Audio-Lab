use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{fence, AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::time::Duration;
use windows::core::imp::{BLOB, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PROPVARIANT};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Vtbl, IAudioClient, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
};

const AGILE_OBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

// An agile completion object with no apartment-bound state. The IAgileObject
// marker interface has the same three-method prefix as IUnknown.
#[repr(C)]
struct Completion {
    vtable: &'static IActivateAudioInterfaceCompletionHandler_Vtbl,
    references: AtomicU32,
    ready: SyncSender<()>,
    params: AUDIOCLIENT_ACTIVATION_PARAMS,
}

static VTABLE: IActivateAudioInterfaceCompletionHandler_Vtbl =
    IActivateAudioInterfaceCompletionHandler_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: query,
            AddRef: add_ref,
            Release: release,
        },
        ActivateCompleted: completed,
    };

unsafe extern "system" fn query(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || iid.is_null() {
        return HRESULT(0x80004003u32 as i32); // E_POINTER
    }
    unsafe { *out = std::ptr::null_mut() };
    let requested = unsafe { *iid };
    if requested == IUnknown::IID
        || requested == IActivateAudioInterfaceCompletionHandler::IID
        || requested == AGILE_OBJECT
    {
        unsafe {
            add_ref(this);
            *out = this;
        }
        HRESULT(0)
    } else {
        HRESULT(0x80004002u32 as i32) // E_NOINTERFACE
    }
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    let owner = unsafe { &*this.cast::<Completion>() };
    owner.references.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    let owner = unsafe { &*this.cast::<Completion>() };
    let remaining = owner.references.fetch_sub(1, Ordering::Release) - 1;
    if remaining == 0 {
        fence(Ordering::Acquire);
        unsafe { drop(Box::from_raw(this.cast::<Completion>())) };
    }
    remaining
}

unsafe extern "system" fn completed(this: *mut c_void, _: *mut c_void) -> HRESULT {
    let owner = unsafe { &*this.cast::<Completion>() };
    let _ = owner.ready.try_send(());
    HRESULT(0)
}

pub(super) fn activate(pid: u32, exclude: bool) -> Result<IAudioClient, String> {
    let (ready, wait) = sync_channel(1);
    let owner = Box::new(Completion {
        vtable: &VTABLE,
        references: AtomicU32::new(1),
        ready,
        params: AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: if exclude {
                        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                    } else {
                        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                    },
                },
            },
        },
    });
    let owner = Box::into_raw(owner);
    // The PROPVARIANT borrows the blob from the completion object. Windows
    // receives a COM reference and the caller retains one through GetActivateResult.
    // PropVariantClear would attempt to free this borrowed memory.
    let params = ManuallyDrop::new(unsafe {
        PROPVARIANT::from_raw(windows::core::imp::PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: PROPVARIANT_0_0 {
                    vt: 65, // VT_BLOB
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                            pBlobData: std::ptr::addr_of_mut!((*owner).params).cast(),
                        },
                    },
                },
            },
        })
    });
    let handler = unsafe { IActivateAudioInterfaceCompletionHandler::from_raw(owner.cast()) };
    let operation = unsafe {
        ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*params), &handler)
    }.map_err(|e| format!("ActivateAudioInterfaceAsync (process loopback requires Windows build 20348 or later): {e}"))?;
    wait.recv_timeout(Duration::from_secs(10))
        .map_err(|e| format!("process loopback activation: {e}"))?;
    let mut result = HRESULT(0);
    let mut interface = None;
    unsafe { operation.GetActivateResult(&mut result, &mut interface) }
        .map_err(|e| format!("process loopback GetActivateResult: {e}"))?;
    result
        .ok()
        .map_err(|e| format!("process loopback activation result: {e}"))?;
    interface
        .ok_or("process loopback activation returned no object")?
        .cast()
        .map_err(|e| format!("process loopback IAudioClient: {e}"))
}
