use clap::Parser;
use serialport::{SerialPort, SerialPortType};
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::thread::sleep;
use std::time::Duration;
use zerocopy::IntoBytes;
use zx297520v3_loader::STAGE1_BASE;
use zx297520v3_loader::err::{Error, Result};
use zx297520v3_loader::header::Header;

const STAGE2_BASE: u32 = 0x27ef0000;

const ACK: u8 = 0x5a;
const DEVICE_ACK: u8 = 0xa5;

const SEND_IMAGE: u8 = 0x7a;
const IMAGE_SETUP_ACCEPTED: u8 = 0xa1;
const IMAGE_ACCEPTED: u8 = 0xa7;

const JUMP: u8 = 0x8a;
const JUMP_ACCEPTED: u8 = 0xa8;

const STAGE2_ACK: u8 = 0x5a;
const STAGE2_DEVICE_ACK: u8 = 0xa7;

const TARGET_VID: u16 = 0x19d2;
const TARGET_PID: u16 = 0x0256;

struct SerialIo {
    port: Box<dyn SerialPort>,
}

impl SerialIo {
    fn open(name: &str) -> Result<Self> {
        let mut port = serialport::new(name, 115_200)
            .timeout(Duration::from_millis(2000))
            .open()?;

        let _ = port.write_data_terminal_ready(true);
        let _ = port.write_request_to_send(true);

        Ok(Self { port })
    }

    fn read_u8(&mut self) -> Result<u8> {
        let mut b = [0u8; 1];
        self.port.read_exact(&mut b)?;
        Ok(b[0])
    }

    fn write_u8(&mut self, val: u8) -> Result<()> {
        self.port.write_all(&[val])?;
        Ok(())
    }

    fn write_u32_be(&mut self, val: u32) -> Result<()> {
        self.port.write_all(&val.to_be_bytes())?;
        Ok(())
    }

    fn write_all(&mut self, buf: &[u8]) -> Result<()> {
        self.port.write_all(buf)?;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.port.flush().map_err(|e| Error::Io(io::Error::from(e)))
    }
}

#[derive(Parser)]
struct Cli {
    /// Stage 1 (tloader or openloader) file
    #[arg(short = '1', long)]
    stage1: PathBuf,

    /// Stage 2 (tboot or upstream U-Boot) file
    #[arg(short = '2', long)]
    stage2: PathBuf,

    /// Explicit COM port name (e.g. COM5). If omitted, auto-detects Bootloader port
    #[arg(short, long)]
    port: Option<String>,

    /// Sync with stock tboot
    #[arg(short, long)]
    stock: bool,

    /// Run Joselito to disable secure boot
    #[arg(short, long)]
    exploit: bool,
}

fn find_bootloader_port(explicit_port: Option<&str>) -> Result<Option<String>> {
    if let Some(p) = explicit_port {
        return Ok(Some(p.to_string()));
    }

    let ports = serialport::available_ports()?;
    let mut candidates = Vec::new();

    for p in ports {
        if let SerialPortType::UsbPort(info) = p.port_type
            && info.vid == TARGET_VID
            && info.pid == TARGET_PID
        {
            let desc = info.product.clone().unwrap_or_default().to_lowercase();
            if desc.contains("bootloader") {
                return Ok(Some(p.port_name));
            }
            if !desc.contains("log") {
                candidates.push(p.port_name);
            }
        }
    }

    Ok(candidates.into_iter().next())
}

fn ack(io: &mut SerialIo) -> Result<()> {
    io.write_u8(ACK)?;
    io.flush()?;
    if io.read_u8()? == DEVICE_ACK { Ok(()) } else { Err(Error::InvalidAck) }
}

fn stage2_ack(io: &mut SerialIo) -> Result<()> {
    io.write_u8(STAGE2_ACK)?;
    io.flush()?;
    if io.read_u8()? == STAGE2_DEVICE_ACK { Ok(()) } else { Err(Error::InvalidAck) }
}

fn send_image(io: &mut SerialIo, base: u32, data: &[u8], chunk_size: usize) -> Result<()> {
    io.write_u8(SEND_IMAGE)?;
    io.write_u32_be(base)?;
    io.write_u32_be(data.len() as u32)?;
    io.flush()?;

    if io.read_u8()? != IMAGE_SETUP_ACCEPTED {
        return Err(Error::StageSetupNotAccepted);
    }

    for chunk in data.chunks(chunk_size) {
        io.write_all(chunk)?;
        io.flush()?;
    }

    if io.read_u8()? == IMAGE_ACCEPTED { Ok(()) } else { Err(Error::StageNotAccepted) }
}

fn jumpout(io: &mut SerialIo, addr: u32) -> Result<()> {
    io.write_u8(JUMP)?;
    io.write_u32_be(addr)?;
    io.flush()?;
    if io.read_u8()? == JUMP_ACCEPTED { Ok(()) } else { Err(Error::JumpNotAccepted) }
}

fn joselito(io: &mut SerialIo, addr: u32) -> Result<()> {
    println!("Joselito run");

    let entry = addr.to_le_bytes();
    let mut payload = vec![];

    for _ in (0..0x20).step_by(4) {
        payload.extend_from_slice(&entry);
    }

    /* pop {r4, pc} goes boom */
    println!("Set jump addr to {:#x}", addr);
    send_image(io, 0x81FD0, &payload, 0x2000)?;
    println!("Secure boot is disabled");

    Ok(())
}

fn entry() -> Result<()> {
    let cli = Cli::parse();

    println!("Waiting for the Bootloader COM port...");
    let port_name = loop {
        match find_bootloader_port(cli.port.as_deref())? {
            Some(name) => break name,
            None => sleep(Duration::from_millis(500)),
        }
    };

    let mut io = SerialIo::open(&port_name)?;
    println!("Connected to {port_name}");
    ack(&mut io)?;

    let mut payload = fs::read(cli.stage1)?;

    let size = size_of::<Header>();
    match Header::try_read(&payload[..size]) {
        Ok(header) => {
            if cli.exploit {
                joselito(&mut io, header.entry | 1)?;
            } else {
                println!("{header}");
            }
        }
        Err(_) => {
            if cli.exploit {
                joselito(&mut io, STAGE1_BASE | 1)?;
            } else {
                let mut header = Header::default();
                header.entry = STAGE1_BASE + size as u32 | 1;
                header.data_size = payload.len() as u32;

                let mut payload_with_header = Vec::with_capacity(payload.len() + size);
                payload_with_header.resize(size, 0);

                if let Err(e) = header.write_to(&mut payload_with_header[..size]) {
                    eprintln!("Error on appending header: {e}");
                } else {
                    println!("Appended header to the image, size: {:#x}", size);
                    println!("===============================================");
                    println!("{header}");
                    println!("===============================================");
                    payload_with_header.extend(payload);
                    payload = payload_with_header;
                }
            }
        }
    }

    println!("Uploading stage 1");
    send_image(&mut io, STAGE1_BASE, &payload, 0x2000)?;

    println!("Jumping to stage 1");
    jumpout(&mut io, STAGE1_BASE)?;

    ack(&mut io)?;
    println!("Uploading stage 2");
    send_image(&mut io, STAGE2_BASE, &fs::read(cli.stage2)?, 0x20000)?;
    println!("Jumping to stage 2");
    jumpout(&mut io, STAGE2_BASE)?;

    if cli.stock {
        stage2_ack(&mut io)?;
        println!("Got loader sync");
    };

    Ok(())
}

fn main() -> core::result::Result<(), String> {
    if let Err(e) = entry() { Err(e.to_string()) } else { Ok(()) }
}