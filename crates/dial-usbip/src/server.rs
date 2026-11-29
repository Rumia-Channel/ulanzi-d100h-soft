//! usbip-win2 server: listens on the attach port, exports the emulated
//! Speed Editor as a virtual USB device and shuttles URBs between the
//! host VHCI driver and `SpeedEditor`.
//!
//! Wire format follows usbip-win2's reduced protocol: after the
//! OP_REQ_IMPORT handshake, each packet is a 48-byte header
//! (command, seqnum, devid, direction, ep) plus a variable payload.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

use crate::device::{ControlReply, INTERRUPT_INTERVAL_MS, PID, SpeedEditor, VID};

const INTERRUPT_INTERVAL: Duration = Duration::from_millis(INTERRUPT_INTERVAL_MS as u64);

const USBIP_VERSION: u16 = 0x0111;

// op_code_t
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;

// usbip commands (USBIP_CMD_SUBMIT/UNLINK/RET_SUBMIT/RET_UNLINK)
const CMD_SUBMIT: u32 = 1;
const CMD_UNLINK: u32 = 2;
const RET_SUBMIT: u32 = 3;
const RET_UNLINK: u32 = 4;
const ST_OK: u32 = 0;
const ST_STALL: u32 = 0x01;
const ST_DEV_BUSY: u32 = 0x06;

const DIR_OUT: u32 = 0;
const DIR_IN: u32 = 1;

const DEV_PATH_MAX: usize = 256;
const BUS_ID_SIZE: usize = 32;
const BUS_ID: &[u8] = b"1-1";

enum Urb {
    Submit { seqnum: u32, direction: u32, ep: u32, setup: u64, payload: Vec<u8> },
    Unlink { seqnum: u32, target: u32 },
}

pub struct Server {
    device: SpeedEditor,
}

impl Server {
    pub fn new(device: SpeedEditor) -> Self {
        Self { device }
    }

    /// Listen on `port` and serve attaches until the task is cancelled.
    pub async fn run(self, port: u16) -> io::Result<()> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        loop {
            let (socket, _peer) = listener.accept().await?;
            let device = self.device.clone();
            tokio::spawn(async move {
                if let Err(e) = serve_connection(socket, device).await {
                    eprintln!("usbip: connection ended: {e}");
                }
            });
        }
    }
}

// usbip device-info (312 bytes, big-endian scalars)
fn encode_device_info() -> Vec<u8> {
    let mut v = Vec::with_capacity(312);
    let mut path = [0u8; DEV_PATH_MAX];
    let path_str = b"/sys/devices/virtual/d100h-speed-editor";
    path[..path_str.len()].copy_from_slice(path_str);
    v.extend_from_slice(&path);
    let mut busid = [0u8; BUS_ID_SIZE];
    busid[..BUS_ID.len()].copy_from_slice(BUS_ID);
    v.extend_from_slice(&busid);
    v.extend_from_slice(&(1u32).to_be_bytes()); // busnum
    v.extend_from_slice(&(1u32).to_be_bytes()); // devnum
    v.extend_from_slice(&(2u32).to_be_bytes()); // speed: full
    v.extend_from_slice(&VID.to_be_bytes());
    v.extend_from_slice(&PID.to_be_bytes());
    v.extend_from_slice(&0x0102u16.to_be_bytes()); // bcdDevice
    v.push(0xef); // bDeviceClass
    v.push(0x02); // bDeviceSubClass
    v.push(0x01); // bDeviceProtocol
    v.push(1); // bConfigurationValue
    v.push(1); // bNumConfigurations
    v.push(3); // bNumInterfaces
    debug_assert_eq!(v.len(), 312);
    v
}

async fn serve_connection(socket: TcpStream, device: SpeedEditor) -> io::Result<()> {
    let mut socket = socket;
    socket.set_nodelay(true).ok();

    // Handshake phase: server
    // listing requests until an import succeeds.
    loop {
        let mut op = [0u8; 8];
        socket.read_exact(&mut op).await?;
        let version = u16::from_be_bytes([op[0], op[1]]);
        let code = u16::from_be_bytes([op[2], op[3]]);
        if version != USBIP_VERSION {
            send_op_reply(&mut socket, code, ST_DEV_BUSY).await?;
            continue;
        }
        match code {
            OP_REQ_DEVLIST => {
                // reply header + ndev + device + one interface
                let mut out = Vec::with_capacity(320);
                out.extend_from_slice(&USBIP_VERSION.to_be_bytes());
                out.extend_from_slice(&OP_REP_DEVLIST.to_be_bytes());
                out.extend_from_slice(&ST_OK.to_be_bytes());
                out.extend_from_slice(&(1u32).to_be_bytes()); // ndev
                out.extend_from_slice(&encode_device_info());
                socket.write_all(&out).await?;
            }
            OP_REQ_IMPORT => {
                let mut busid = [0u8; BUS_ID_SIZE];
                socket.read_exact(&mut busid).await?;
                if !device.attach() {
                    send_op_reply(&mut socket, code, ST_DEV_BUSY).await?;
                    return Ok(());
                }
                let mut out = Vec::with_capacity(320);
                out.extend_from_slice(&USBIP_VERSION.to_be_bytes());
                out.extend_from_slice(&OP_REP_IMPORT.to_be_bytes());
                out.extend_from_slice(&ST_OK.to_be_bytes());
                out.extend_from_slice(&encode_device_info());
                let result = match socket.write_all(&out).await {
                    Ok(()) => {
                        eprintln!("usbip: 1-1 imported");
                        urb_loop(socket, device.clone()).await
                    }
                    Err(error) => Err(error),
                };
                eprintln!("usbip: urb loop exited: {result:?}");
                device.detach();
                return result;
            }
            other => {
                send_op_reply(&mut socket, other, ST_DEV_BUSY).await?;
            }
        }
    }
}

async fn send_op_reply(socket: &mut TcpStream, code: u16, status: u32) -> io::Result<()> {
    let rep = match code {
        0x8003 => OP_REP_IMPORT,
        0x8005 => OP_REP_DEVLIST,
        _ => code & 0x7fff,
    };
    let mut out = Vec::with_capacity(12);
    out.extend_from_slice(&USBIP_VERSION.to_be_bytes());
    out.extend_from_slice(&rep.to_be_bytes());
    out.extend_from_slice(&status.to_be_bytes());
    socket.write_all(&out).await
}

// usbip_header: 48 bytes. usbip_header_basic (20B) then command-specific
// fields; all 32-bit fields are big-endian. Setup is 8 wire bytes.
fn read_urb_header(buf: &[u8; 48]) -> (u32, u32, u32, u32, u32, u64) {
    let command = u32::from_be_bytes(buf[0..4].try_into().unwrap());
    let seqnum = u32::from_be_bytes(buf[4..8].try_into().unwrap());
    let direction = u32::from_be_bytes(buf[0x0c..0x10].try_into().unwrap());
    let ep = u32::from_be_bytes(buf[0x10..0x14].try_into().unwrap());
    let transfer_buffer_length = u32::from_be_bytes(buf[0x18..0x1c].try_into().unwrap());
    let setup = u64::from_le_bytes(buf[0x28..0x30].try_into().unwrap());
    (command, seqnum, direction, ep, transfer_buffer_length, setup)
}

/// 48-byte RET_SUBMIT header: command/seqnum at 0/4, status at 0x14,
/// actual_length at 0x18, rest zero.
fn urb_reply_header(seqnum: u32, status: u32, actual: u32) -> [u8; 48] {
    let mut h = [0u8; 48];
    h[0..4].copy_from_slice(&RET_SUBMIT.to_be_bytes());
    h[4..8].copy_from_slice(&seqnum.to_be_bytes());
    h[0x14..0x18].copy_from_slice(&status.to_be_bytes());
    h[0x18..0x1c].copy_from_slice(&actual.to_be_bytes());
    h[0x20..0x24].copy_from_slice(&0xffff_ffffu32.to_be_bytes()); // number_of_packets
    h
}

async fn write_ret_submit(
    write: &mut tokio::net::tcp::OwnedWriteHalf,
    seqnum: u32,
    status: u32,
    payload: &[u8],
) -> io::Result<()> {
    let mut out = Vec::with_capacity(48 + payload.len());
    out.extend_from_slice(&urb_reply_header(seqnum, status, payload.len() as u32));
    out.extend_from_slice(payload);
    write.write_all(&out).await
}

/// Serve one imported device connection: read URBs, answer control
/// transfers synchronously, park interrupt-IN URBs until the device has
/// input to report.
async fn urb_loop(socket: TcpStream, device: SpeedEditor) -> io::Result<()> {
    let (mut read, mut write) = socket.into_split();
    let (urb_tx, mut urb_rx) = mpsc::unbounded_channel::<Urb>();

    let reader = tokio::spawn(async move {
        // ULANZI_USBIP_PCAP: append every OUT payload as one hex line
        // for firmware-update plateau analysis. A missing path or an
        // open failure just disables capture.
        let mut pcap = std::env::var_os("ULANZI_USBIP_PCAP").and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
        });
        loop {
            let mut header = [0u8; 48];
            match read.read_exact(&mut header).await {
                Ok(_) => {}
                Err(e) => { eprintln!("urb reader eof/err: {e}"); return; }
            }
            let (command, seqnum, direction, ep, len, setup) = read_urb_header(&header);
            eprintln!("urb hdr: cmd={command:#x} seq={seqnum} dir={direction} ep={ep:#x} len={len} raw={:02x?}", &header[..16]);
            match command {
                CMD_SUBMIT => {
                    let mut payload = vec![0u8; len as usize];
                    if direction == DIR_OUT && len > 0 && read.read_exact(&mut payload).await.is_err() {
                        eprintln!("urb reader payload err seq={seqnum}");
                        return;
                    }
                    if direction == DIR_OUT && len > 0 {
                        if let Some(file) = pcap.as_mut() {
                            let mut line = format!("OUT seq={seqnum} ep={ep} len={len}");
                            for b in &payload {
                                line.push_str(&format!(" {b:02x}"));
                            }
                            line.push('\n');
                            // Capture is best-effort: a full/locked disk
                            // must never break the emulated device.
                            let _ = file.write_all(line.as_bytes());
                        }
                    }
                    if urb_tx.send(Urb::Submit { seqnum, direction, ep, setup, payload }).is_err() {
                        return;
                    }
                }
                CMD_UNLINK => {
                    // unlink target seqnum is embedded at header offset 0x14
                    let target = u32::from_be_bytes(header[0x14..0x18].try_into().unwrap());
                    if urb_tx.send(Urb::Unlink { seqnum, target }).is_err() {
                        return;
                    }
                }
                other => { eprintln!("urb reader: unknown cmd {other}"); return; }
            }
        }
    });

    let mut in_queue = VecDeque::new();
    let mut next_interrupt_at = None;

    loop {
        let urb = tokio::select! {
            urb = urb_rx.recv() => {
                let Some(urb) = urb else { break };
                Some(urb)
            }
            _ = async {
                if let Some(deadline) = next_interrupt_at {
                    sleep_until(deadline).await;
                } else {
                    device.wait_input().await;
                }
            }, if !in_queue.is_empty() => {
                next_interrupt_at = None;
                None
            },
        };
        match urb {
            Some(Urb::Submit { seqnum, direction, ep, setup, payload }) => {
                if direction == DIR_IN && ep != 0 {
                    // Interrupt IN: park until input arrives.
                    in_queue.push_back(seqnum);
                } else if direction == DIR_OUT && ep == 0 {
                    // Control OUT with data stage already collected.
                    match device.control(setup, &payload) {
                        ControlReply::Data(d) => write_ret_submit(&mut write, seqnum, 0, &d).await?,
                        ControlReply::Stall => write_ret_submit(&mut write, seqnum, ST_STALL, &[]).await?,
                    }
                } else if direction == DIR_OUT && ep != 0 {
                    // Interrupt OUT payload = raw report bytes
                    let status = if device.control_output(&payload) {
                        ST_OK
                    } else {
                        ST_STALL
                    };
                    write_ret_submit(&mut write, seqnum, status, &[]).await?;
                } else {
                    // Control IN (ep 0, dir in). wLength caps the reply:
                    // sending more than the host asked fails the URB.
                    let wlen = ((setup >> 48) & 0xffff) as usize;
                    match device.control(setup, &[]) {
                        ControlReply::Data(d) => {
                            let d = &d[..d.len().min(wlen)];
                            eprintln!("ctrl in seq={seqnum} setup={setup:016x} -> {}B", d.len());
                            write_ret_submit(&mut write, seqnum, 0, d).await?
                        }
                        ControlReply::Stall => {
                            eprintln!("ctrl in seq={seqnum} setup={setup:016x} -> STALL");
                            write_ret_submit(&mut write, seqnum, ST_STALL, &[]).await?
                        }
                    }
                }
            }
            Some(Urb::Unlink { seqnum, target }) => {
                let before = in_queue.len();
                in_queue.retain(|&s| s != target);
                // RET_UNLINK (0x04): -ECONNRESET when we actually cancelled
                let mut out = Vec::with_capacity(48);
                let mut h = [0u8; 48];
                h[0..4].copy_from_slice(&RET_UNLINK.to_be_bytes());
                h[4..8].copy_from_slice(&seqnum.to_be_bytes());
                let st: u32 = if in_queue.len() < before { (-104i32) as u32 } else { 0 };
                h[0x14..0x18].copy_from_slice(&st.to_be_bytes());
                out.extend_from_slice(&h);
                write.write_all(&out).await?;
            }
            None => {}
        }

        // VHCI can resubmit immediately; model the full-speed endpoint's bInterval
        // so a spinning wheel integrates over a USB poll rather than a TCP round trip.
        if next_interrupt_at.is_none()
            && let Some(&seq) = in_queue.front()
            && let Some(report) = device.take_input_report()
        {
            in_queue.pop_front();
            write_ret_submit(&mut write, seq, 0, &report).await?;
            next_interrupt_at = Some(Instant::now() + INTERRUPT_INTERVAL);
        }
    }

    let _ = reader.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{sleep, timeout};

    fn in_submit(seq: u32, ep: u32, length: u32, setup: [u8; 8]) -> [u8; 48] {
        let mut header = [0; 48];
        header[..4].copy_from_slice(&CMD_SUBMIT.to_be_bytes());
        header[4..8].copy_from_slice(&seq.to_be_bytes());
        header[12..16].copy_from_slice(&DIR_IN.to_be_bytes());
        header[16..20].copy_from_slice(&ep.to_be_bytes());
        header[24..28].copy_from_slice(&length.to_be_bytes());
        header[40..48].copy_from_slice(&setup);
        header
    }

    #[tokio::test]
    async fn only_one_usbip_client_can_consume_device_input() {
        timeout(Duration::from_secs(3), async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let device = SpeedEditor::new();
            let mut request = [0; 8 + BUS_ID_SIZE];
            request[..2].copy_from_slice(&USBIP_VERSION.to_be_bytes());
            request[2..4].copy_from_slice(&OP_REQ_IMPORT.to_be_bytes());
            request[8..8 + BUS_ID.len()].copy_from_slice(BUS_ID);

            let mut first = TcpStream::connect(addr).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let first_server = tokio::spawn(serve_connection(socket, device.clone()));
            first.write_all(&request).await.unwrap();
            let mut success = [0; 320];
            first.read_exact(&mut success).await.unwrap();
            assert_eq!(&success[4..8], &ST_OK.to_be_bytes());

            let mut second = TcpStream::connect(addr).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let second_server = tokio::spawn(serve_connection(socket, device.clone()));
            second.write_all(&request).await.unwrap();
            let mut busy = [0; 8];
            second.read_exact(&mut busy).await.unwrap();
            assert_eq!(&busy[2..4], &OP_REP_IMPORT.to_be_bytes());
            assert_eq!(&busy[4..8], &ST_DEV_BUSY.to_be_bytes());
            second_server.await.unwrap().unwrap();

            first.write_all(&in_submit(1, 1, 13, [0; 8])).await.unwrap();
            device.queue_jog(1);
            let mut input = [0; 55];
            first.read_exact(&mut input).await.unwrap();
            assert_eq!(&input[48..], &[0x03, 0, 23, 0, 0, 0, 0xff]);
            drop(first);
            first_server.await.unwrap().unwrap();

            let mut next = TcpStream::connect(addr).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let next_server = tokio::spawn(serve_connection(socket, device));
            next.write_all(&request).await.unwrap();
            next.read_exact(&mut success).await.unwrap();
            assert_eq!(&success[4..8], &ST_OK.to_be_bytes());
            drop(next);
            next_server.await.unwrap().unwrap();
        })
        .await
        .expect("exclusive import did not complete");
    }

    #[tokio::test]
    async fn jog_wakes_parked_interrupt_after_idle() {
        timeout(Duration::from_secs(3), async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let device = SpeedEditor::new();
            device.attach();
            let server = tokio::spawn(urb_loop(socket, device.clone()));

            client.write_all(&in_submit(1, 1, 13, [0; 8])).await.unwrap();
            // The following descriptor reply confirms that the interrupt poll
            // was processed. Send nothing else after that reply.
            let descriptor_setup = [0x80, 0x06, 0, 0x01, 0, 0, 2, 0];
            client.write_all(&in_submit(2, 0, 2, descriptor_setup)).await.unwrap();
            let mut descriptor_reply = [0; 50];
            client.read_exact(&mut descriptor_reply).await.unwrap();
            assert_eq!(&descriptor_reply[4..8], &2u32.to_be_bytes());
            assert_eq!(&descriptor_reply[48..], &[0x12, 0x01]);

            sleep(Duration::from_millis(100)).await; // Past the old 50 ms wait.
            device.queue_jog(1);
            let mut jog_reply = [0; 55];
            client.read_exact(&mut jog_reply).await.unwrap();
            assert_eq!(&jog_reply[0..4], &RET_SUBMIT.to_be_bytes());
            assert_eq!(&jog_reply[4..8], &1u32.to_be_bytes());
            assert_eq!(&jog_reply[20..28], &[0, 0, 0, 0, 0, 0, 0, 7]);
            assert_eq!(&jog_reply[48..], &[0x03, 0, 23, 0, 0, 0, 0xff]);

            drop(client);
            server.await.unwrap().unwrap();
        })
        .await
        .expect("parked interrupt URB did not complete after a jog detent");
    }

    #[tokio::test]
    async fn interrupt_in_reports_observe_endpoint_interval() {
        timeout(Duration::from_secs(3), async {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let device = SpeedEditor::new();
            device.attach();
            for _ in 0..4 {
                device.tap_key(crate::SpeedEditorKey::StopPlay as u16);
            }
            let server = tokio::spawn(urb_loop(socket, device));

            let start = Instant::now();
            for seq in 1..=8 {
                client.write_all(&in_submit(seq, 1, 13, [0; 8])).await.unwrap();
            }
            for seq in 1..=8u32 {
                let mut reply = [0; 61];
                client.read_exact(&mut reply).await.unwrap();
                assert_eq!(&reply[4..8], &seq.to_be_bytes());
                let key = if seq % 2 == 1 { 0x3c } else { 0 };
                assert_eq!(&reply[48..51], &[0x04, key, 0]);
            }
            assert!(start.elapsed() >= INTERRUPT_INTERVAL * 7);
            drop(client);
            server.await.unwrap().unwrap();
        })
        .await
        .expect("interrupt IN responses did not arrive");
    }

    #[test]
    fn urb_header_roundtrip() {
        let mut buf = [0u8; 48];
        buf[0..4].copy_from_slice(&CMD_SUBMIT.to_be_bytes());
        buf[4..8].copy_from_slice(&7u32.to_be_bytes());
        buf[0x0c..0x10].copy_from_slice(&DIR_IN.to_be_bytes());
        buf[0x10..0x14].copy_from_slice(&1u32.to_be_bytes());
        buf[0x18..0x1c].copy_from_slice(&64u32.to_be_bytes());
        let (cmd, seq, dir, ep, len, _setup) = read_urb_header(&buf);
        assert_eq!(cmd, CMD_SUBMIT);
        assert_eq!(seq, 7);
        assert_eq!(dir, DIR_IN);
        assert_eq!(ep, 1);
        assert_eq!(len, 64);
    }
}
