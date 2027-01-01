//! Core Audio, which is part of macOS.

use std::ffi::{CStr, c_char, c_void};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use std::{mem, ptr, slice, thread};

use super::{Direction, Ring};

type Status = i32;
type Object = u32;
type Proc = extern "C" fn(Object, *const c_void, *const BufferList, *const c_void, *mut BufferList, *const c_void, *mut c_void) -> Status;
type ProcId = Option<Proc>;

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
struct Buffer {
    channels: u32,
    bytes: u32,
    data: *mut c_void,
}

/// Followed in memory by the rest of its buffers.
#[repr(C)]
struct BufferList {
    count: u32,
    first: Buffer,
}

/// AudioStreamBasicDescription
#[repr(C)]
#[derive(Default)]
struct Format {
    rate: f64,
    id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(o: Object, a: *const Address, qn: u32, q: *const c_void, size: *mut u32) -> Status;
    fn AudioObjectGetPropertyData(o: Object, a: *const Address, qn: u32, q: *const c_void, size: *mut u32, data: *mut c_void) -> Status;
    fn AudioDeviceCreateIOProcID(o: Object, p: Proc, client: *mut c_void, id: *mut ProcId) -> Status;
    fn AudioDeviceDestroyIOProcID(o: Object, id: ProcId) -> Status;
    fn AudioDeviceStart(o: Object, id: ProcId) -> Status;
    fn AudioDeviceStop(o: Object, id: ProcId) -> Status;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringGetCString(s: *const c_void, buf: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFRelease(o: *const c_void);
}

const SYSTEM: Object = 1;
const UTF8: u32 = 0x0800_0100;
const FLOAT: u32 = 1;

const fn code(name: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*name)
}

fn address(selector: &[u8; 4], direction: Option<Direction>) -> Address {
    let scope = match direction {
        None => b"glob",
        Some(Direction::In) => b"inpt",
        Some(Direction::Out) => b"outp",
    };
    Address { selector: code(selector), scope: code(scope), element: 0 }
}

fn size_of_property(o: Object, a: &Address) -> Option<u32> {
    let mut size = 0;
    let status = unsafe { AudioObjectGetPropertyDataSize(o, a, 0, ptr::null(), &mut size) };
    (status == 0).then_some(size)
}

/// Read a property of a fixed size. `T` must be valid whatever its bytes are.
fn property<T>(o: Object, a: &Address, mut value: T) -> Option<T> {
    let mut size = mem::size_of::<T>() as u32;
    let status = unsafe { AudioObjectGetPropertyData(o, a, 0, ptr::null(), &mut size, (&raw mut value).cast()) };
    (status == 0 && size as usize == mem::size_of::<T>()).then_some(value)
}

fn all_devices() -> Vec<Object> {
    let a = address(b"dev#", None);
    let Some(mut size) = size_of_property(SYSTEM, &a) else { return Vec::new() };
    let mut list = vec![0 as Object; size as usize / mem::size_of::<Object>()];
    let status = unsafe { AudioObjectGetPropertyData(SYSTEM, &a, 0, ptr::null(), &mut size, list.as_mut_ptr().cast()) };
    list.truncate(if status == 0 { size as usize / mem::size_of::<Object>() } else { 0 });
    list
}

fn name(o: Object) -> Option<String> {
    let text: *const c_void = property(o, &address(b"lnam", None), ptr::null())?;
    if text.is_null() {
        return None;
    }
    let mut buf = [0 as c_char; 512];
    unsafe {
        let ok = CFStringGetCString(text, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0;
        CFRelease(text);
        ok.then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
    }
}

/// A device has streams in each direction that it can be used in.
fn can(o: Object, direction: Direction) -> bool {
    size_of_property(o, &address(b"stm#", Some(direction))).is_some_and(|s| s > 0)
}

pub fn devices(direction: Direction) -> Vec<String> {
    all_devices().into_iter().filter(|o| can(*o, direction)).filter_map(name).collect()
}

/// Runs until dropped.
pub struct Stream {
    device: Object,
    id: ProcId,
    /// The sound thread's share of the ring, from `Arc::into_raw`.
    ring: *const Ring,
}

// The ring may be used from any thread, and the rest are only numbers.
unsafe impl Send for Stream {}

pub fn open(wanted: &str, direction: Direction, ring: Arc<Ring>) -> io::Result<(Stream, u32)> {
    let device = all_devices()
        .into_iter()
        .find(|o| can(*o, direction) && name(*o).as_deref() == Some(wanted))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("there is no sound device \"{wanted}\" to {}", if direction == Direction::In { "receive from" } else { "send to" })))?;
    let format = property(device, &address(b"sfmt", Some(direction)), Format::default())
        .ok_or_else(|| io::Error::other(format!("cannot read the sound format of \"{wanted}\"")))?;
    if format.id != code(b"lpcm") || format.flags & FLOAT == 0 || format.bits != 32 {
        return Err(io::Error::other(format!("\"{wanted}\" uses a sound format we do not know")));
    }
    let check = |status: Status, what: &str| {
        if status == 0 { Ok(()) } else { Err(io::Error::other(format!("cannot {what} \"{wanted}\" (macOS error {status})"))) }
    };
    let proc = if direction == Direction::In { receive } else { play };
    let mut stream = Stream { device, id: None, ring: Arc::into_raw(ring) };
    check(unsafe { AudioDeviceCreateIOProcID(device, proc, stream.ring.cast_mut().cast(), &mut stream.id) }, "open")?;
    check(unsafe { AudioDeviceStart(device, stream.id) }, "start")?;
    Ok((stream, format.rate as u32))
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            if self.id.is_some() {
                AudioDeviceStop(self.device, self.id);
                AudioDeviceDestroyIOProcID(self.device, self.id);
                // The last call to our function may still be ending.
                thread::sleep(Duration::from_millis(50));
            }
            drop(Arc::from_raw(self.ring));
        }
    }
}

/// The samples of each buffer, with its number of channels.
unsafe fn buffers<'a>(list: *const BufferList) -> impl Iterator<Item = (&'a mut [f32], usize)> {
    let count = if list.is_null() { 0 } else { unsafe { (*list).count as usize } };
    (0..count).filter_map(move |i| unsafe {
        let b = &*(&raw const (*list).first).add(i);
        let samples = b.bytes as usize / mem::size_of::<f32>();
        (!b.data.is_null()).then(|| (slice::from_raw_parts_mut(b.data.cast::<f32>(), samples), (b.channels as usize).max(1)))
    })
}

extern "C" fn receive(_: Object, _: *const c_void, input: *const BufferList, _: *const c_void, _: *mut BufferList, _: *const c_void, client: *mut c_void) -> Status {
    let ring = unsafe { &*client.cast::<Ring>() };
    if let Some((samples, channels)) = unsafe { buffers(input) }.next() {
        ring.write(samples.iter().step_by(channels).copied());
    }
    0
}

extern "C" fn play(_: Object, _: *const c_void, _: *const BufferList, _: *const c_void, output: *mut BufferList, _: *const c_void, client: *mut c_void) -> Status {
    let ring = unsafe { &*client.cast::<Ring>() };
    let mut first = true;
    for (samples, channels) in unsafe { buffers(output) } {
        for frame in samples.chunks_mut(channels) {
            frame.fill(if first { ring.take().unwrap_or(0.0) } else { 0.0 });
        }
        first = false;
    }
    0
}
