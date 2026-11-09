//! Process containment and pre-entry holder verification for the Windows S06 test.
use std::{ffi::c_void, mem::size_of, os::windows::io::AsRawHandle, process::Child, ptr};
type Handle = *mut c_void;
#[repr(C)]
struct FileId {
    volume: u64,
    id: [u8; 16],
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(h: Handle) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn DuplicateHandle(
        s: Handle,
        h: Handle,
        d: Handle,
        o: *mut Handle,
        a: u32,
        i: i32,
        options: u32,
    ) -> i32;
    fn GetFileInformationByHandleEx(h: Handle, c: i32, out: Handle, n: u32) -> i32;
}
pub fn holder_identity(child: &Child, raw: usize) -> (u64, [u8; 16]) {
    unsafe {
        let mut dup = ptr::null_mut();
        assert_ne!(
            DuplicateHandle(
                child.as_raw_handle().cast(),
                raw as Handle,
                GetCurrentProcess(),
                &mut dup,
                0,
                0,
                2
            ),
            0,
            "DuplicateHandle: {}",
            std::io::Error::last_os_error()
        );
        let mut id = FileId {
            volume: 0,
            id: [0; 16],
        };
        let ok = GetFileInformationByHandleEx(
            dup,
            18,
            (&mut id as *mut FileId).cast(),
            size_of::<FileId>() as u32,
        );
        let closed = CloseHandle(dup);
        assert_ne!(
            ok,
            0,
            "GetFileInformationByHandleEx: {}",
            std::io::Error::last_os_error()
        );
        assert_ne!(closed, 0);
        println!("holder duplicate closed before governance GO");
        (id.volume, id.id)
    }
}
