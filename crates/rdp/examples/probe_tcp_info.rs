//! 临时探针（本次调试用，之后删）：SIO_TCP_INFO 到底怎么调才回数据。
//!
//! 同一条连接上，分别对「原始句柄」和「DuplicateHandle 复制出来的句柄」各试三种调法，
//! 并把 `returned`、`WSAGetLastError` 与几个必然非零的字段（Mss）一起打出来，用来区分
//! 「调用被拒」「结构没填」「填了但样本是 0」这三种情况。

use std::io::{Read, Write};
use std::os::windows::io::{AsRawSocket, AsSocket};
use windows::Win32::Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
use windows::Win32::Networking::WinSock::{
    SIO_TCP_INFO, SOCKET, TCP_INFO_v0, TCP_INFO_v1, WSAGetLastError, WSAIoctl,
};

fn this_process() -> HANDLE {
    HANDLE(-1isize as *mut core::ffi::c_void)
}

fn report(
    label: &str,
    ok: i32,
    returned: u32,
    mss: u32,
    rtt_us: u32,
    bytes_in: u64,
    bytes_out: u64,
) {
    let err = unsafe { WSAGetLastError() };
    println!(
        "{label:<26} ok={ok:>3} returned={returned:>4} err={err:<28?} mss={mss:>5} rtt_us={rtt_us:>8} in={bytes_in:>10} out={bytes_out:>10}"
    );
}

fn probe_v0(socket: SOCKET, label: &str, version: Option<u32>) {
    let mut info = TCP_INFO_v0::default();
    let mut returned = 0u32;
    let (input, input_len) = match version {
        Some(v) => (Some(&v as *const u32 as *const core::ffi::c_void), 4u32),
        None => (None, 0u32),
    };
    let ok = unsafe {
        WSAIoctl(
            socket,
            SIO_TCP_INFO,
            input,
            input_len,
            Some(&mut info as *mut _ as *mut core::ffi::c_void),
            core::mem::size_of::<TCP_INFO_v0>() as u32,
            &mut returned,
            None,
            None,
        )
    };
    report(
        label,
        ok,
        returned,
        info.Mss,
        info.RttUs,
        info.BytesIn,
        info.BytesOut,
    );
}

fn probe_v1(socket: SOCKET, label: &str) {
    let mut info = TCP_INFO_v1::default();
    let mut returned = 0u32;
    let version = 1u32;
    let ok = unsafe {
        WSAIoctl(
            socket,
            SIO_TCP_INFO,
            Some(&version as *const u32 as *const core::ffi::c_void),
            4,
            Some(&mut info as *mut _ as *mut core::ffi::c_void),
            core::mem::size_of::<TCP_INFO_v1>() as u32,
            &mut returned,
            None,
            None,
        )
    };
    report(
        label,
        ok,
        returned,
        info.Mss,
        info.RttUs,
        info.BytesIn,
        info.BytesOut,
    );
}

fn main() {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:8137".to_owned());
    let mut stream = std::net::TcpStream::connect(&addr).expect("连不上本地监听");
    let raw = stream.as_socket().as_raw_socket();

    let _ = stream.write_all(b"GET / HTTP/1.0\r\nHost: probe\r\n\r\n");
    let mut buffer = [0u8; 4096];
    let mut total = 0usize;
    for _ in 0..4 {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => total += read,
        }
    }
    println!("连接 {addr} 完成，读了 {total} 字节\n");

    let original = SOCKET(raw as usize);
    probe_v0(original, "原始句柄 / 无输入", None);
    probe_v0(original, "原始句柄 / 输入版本0", Some(0));
    probe_v1(original, "原始句柄 / 输入版本1");

    let mut duplicate = HANDLE::default();
    let copied = unsafe {
        DuplicateHandle(
            this_process(),
            HANDLE(raw as *mut _),
            this_process(),
            &mut duplicate,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
    };
    println!("\nDuplicateHandle -> {copied:?}");
    if copied.is_ok() && !duplicate.is_invalid() {
        let socket = SOCKET(duplicate.0 as usize);
        println!();
        probe_v0(socket, "复制句柄 / 无输入", None);
        probe_v0(socket, "复制句柄 / 输入版本0", Some(0));
        probe_v1(socket, "复制句柄 / 输入版本1");
        let _ = unsafe { CloseHandle(duplicate) };
    }
}
