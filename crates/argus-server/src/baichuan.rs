//! Reolink's own protocol ("Baichuan", TCP port 9000), just enough to log
//! in and talk through a camera's speaker. The Reolink app talks to the
//! doorbell this way; the doorbell's RTSP and ONVIF have no back-channel.
//!
//! A message is a header (little-endian):
//!
//! | bytes | field |
//! | --- | --- |
//! | 4 | magic `0x0abcdef0` |
//! | 4 | message id (1 login, 10 talk ability, 11 talk reset, 201 talk config, 202 talk) |
//! | 4 | body length |
//! | 1 | channel |
//! | 1 | stream type |
//! | 2 | message number (the reply carries the same one) |
//! | 2 | response code (200 is good) |
//! | 2 | class |
//! | 4 | payload offset, only for classes `0x6414` and `0x0000` |
//!
//! then the body: an XML "extension" (the first `payload offset` bytes)
//! and a payload (XML, or binary when the extension says `binaryData`).
//!
//! Logging in: an empty legacy login (class `0x6514`) whose response code
//! asks for AES (`0xdc12`); the camera answers with a nonce (code
//! `0xddXX`, the low byte saying which encryption it chose), then a modern
//! login with MD5(user + nonce) and MD5(password + nonce). XML is then
//! encrypted with AES-128-CFB, key = the first 16 characters of
//! MD5("{nonce}-{password}") in upper-case hex, IV "0123456789abcdef"; or
//! with Reolink's XOR scheme on older cameras. Binary payloads are sent as
//! they are.
//!
//! Talking: ask for the talk ability (which audio the speaker takes, IMA
//! ADPCM at 16 kHz on the doorbell), send a talk config, stream audio in
//! talk messages, and finish with a talk reset.
//!
//! Errors never carry the password.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use md5::{Digest, Md5};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, mpsc};
use tracing::debug;

pub const PORT: u16 = 9000;

const MAGIC: u32 = 0x0abc_def0;
const MAGIC_REV: u32 = 0x0fed_cba0;

pub const MSG_LOGIN: u32 = 1;
pub const MSG_TALK_ABILITY: u32 = 10;
pub const MSG_TALK_RESET: u32 = 11;
pub const MSG_TALK_CONFIG: u32 = 201;
pub const MSG_TALK: u32 = 202;
/// The camera asks whether we're still there; we answer 200.
const MSG_KEEPALIVE: u32 = 234;

const CLASS_LEGACY: u16 = 0x6514;
const CLASS_MODERN: u16 = 0x6414;
const CLASS_REPLY: u16 = 0x0000;

const XML_KEY: [u8; 8] = [0x1F, 0x2D, 0x3C, 0x4B, 0x5A, 0x69, 0x78, 0xFF];
const AES_IV: &[u8; 16] = b"0123456789abcdef";

/// Bodies bigger than this are refused (a corrupt length would otherwise
/// have us allocate gigabytes).
const MAX_BODY: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub msg_id: u32,
    pub body_len: u32,
    pub channel: u8,
    pub stream_type: u8,
    pub msg_num: u16,
    pub code: u16,
    pub class: u16,
    pub payload_offset: Option<u32>,
}

fn has_offset(class: u16) -> bool {
    matches!(class, CLASS_MODERN | CLASS_REPLY)
}

impl Header {
    pub fn encoded_len(&self) -> usize {
        if self.payload_offset.is_some() {
            24
        } else {
            20
        }
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&MAGIC.to_le_bytes());
        out.extend_from_slice(&self.msg_id.to_le_bytes());
        out.extend_from_slice(&self.body_len.to_le_bytes());
        out.push(self.channel);
        out.push(self.stream_type);
        out.extend_from_slice(&self.msg_num.to_le_bytes());
        out.extend_from_slice(&self.code.to_le_bytes());
        out.extend_from_slice(&self.class.to_le_bytes());
        if let Some(o) = self.payload_offset {
            out.extend_from_slice(&o.to_le_bytes());
        }
    }

    /// Reads the first 20 bytes; `offset` is the 4 after them, when the
    /// class has them.
    pub fn parse(b: &[u8; 20]) -> Result<Self> {
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let u16_at = |i: usize| u16::from_le_bytes(b[i..i + 2].try_into().unwrap());
        let magic = u32_at(0);
        if magic != MAGIC && magic != MAGIC_REV {
            bail!("not a Reolink message (magic {magic:#010x})");
        }
        let class = u16_at(18);
        Ok(Header {
            msg_id: u32_at(4),
            body_len: u32_at(8),
            channel: b[12],
            stream_type: b[13],
            msg_num: u16_at(14),
            code: u16_at(16),
            class,
            payload_offset: has_offset(class).then_some(0),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Crypto {
    None,
    /// Reolink's XOR scheme.
    Xor,
    Aes([u8; 16]),
}

/// Reolink's XOR "encryption" (it's its own inverse). `offset` is the
/// message's channel.
pub fn xor(offset: u8, buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b ^= XML_KEY[(offset as usize + i) % 8] ^ offset;
    }
}

/// The AES key for a nonce and password.
pub fn aes_key(nonce: &str, password: &str) -> [u8; 16] {
    let hex = md5_hex(&format!("{nonce}-{password}"));
    let mut k = [0u8; 16];
    k.copy_from_slice(&hex.as_bytes()[..16]);
    k
}

fn aes(key: &[u8; 16], encrypt: bool, buf: &mut [u8]) {
    use aes::cipher::{AsyncStreamCipher, KeyIvInit};
    if encrypt {
        cfb_mode::Encryptor::<aes::Aes128>::new(key.into(), AES_IV.into()).encrypt(buf);
    } else {
        cfb_mode::Decryptor::<aes::Aes128>::new(key.into(), AES_IV.into()).decrypt(buf);
    }
}

/// Never shows the key.
impl std::fmt::Debug for Crypto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Crypto::None => "none",
            Crypto::Xor => "XOR",
            Crypto::Aes(_) => "AES",
        })
    }
}

impl Crypto {
    pub fn encrypt(&self, channel: u8, buf: &mut [u8]) {
        match self {
            Crypto::None => {}
            Crypto::Xor => xor(channel, buf),
            Crypto::Aes(k) => aes(k, true, buf),
        }
    }

    pub fn decrypt(&self, channel: u8, buf: &mut [u8]) {
        match self {
            Crypto::None => {}
            Crypto::Xor => xor(channel, buf),
            Crypto::Aes(k) => aes(k, false, buf),
        }
    }
}

/// Upper-case hex MD5.
pub fn md5_hex(s: &str) -> String {
    Md5::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

/// A message as received, decrypted.
#[derive(Clone, Debug)]
pub struct Msg {
    pub header: Header,
    /// The XML extension, if any.
    pub ext: Vec<u8>,
    /// The payload: XML unless the extension says it's binary.
    pub payload: Vec<u8>,
}

impl Msg {
    pub fn ext_str(&self) -> &str {
        std::str::from_utf8(&self.ext).unwrap_or("")
    }

    pub fn payload_str(&self) -> &str {
        std::str::from_utf8(&self.payload).unwrap_or("")
    }
}

/// The text of the first `<tag>…</tag>` in `xml`.
pub fn tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let mut from = 0;
    loop {
        let start = from + xml[from..].find(&open)?;
        let after = start + open.len();
        // `<tag>` or `<tag attr…>`, not `<tagger>`.
        match xml[after..].chars().next()? {
            '>' | ' ' | '/' => {}
            _ => {
                from = after;
                continue;
            }
        }
        let gt = after + xml[after..].find('>')?;
        if xml[..gt].ends_with('/') {
            return Some("");
        }
        let close = format!("</{tag}>");
        let end = gt + 1 + xml[gt + 1..].find(&close)?;
        return Some(xml[gt + 1..end].trim());
    }
}

const XML_HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n";

/// `<Extension>` with a channel, and `binaryData` for audio.
pub fn extension(channel: u8, binary: bool) -> String {
    let bin = if binary {
        "<binaryData>1</binaryData>\n"
    } else {
        ""
    };
    format!(
        "{XML_HEAD}<Extension version=\"1.1\">\n<channelId>{channel}</channelId>\n{bin}</Extension>\n"
    )
}

/// The speaker's audio format, from the talk ability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub duplex: String,
    pub stream_mode: String,
    pub audio_type: String,
    pub sample_rate: u32,
    pub sample_precision: u32,
    /// Bytes per encoded block, as the camera counts them.
    pub length_per_encoder: u32,
    pub sound_track: String,
}

impl AudioFormat {
    pub fn parse(xml: &str) -> Result<Self> {
        let get = |t: &str| tag(xml, t).with_context(|| format!("talk ability has no {t}"));
        let num = |t: &str| -> Result<u32> {
            get(t)?
                .parse()
                .with_context(|| format!("talk ability's {t} isn't a number"))
        };
        Ok(AudioFormat {
            duplex: tag(xml, "duplex").unwrap_or("FDX").to_owned(),
            stream_mode: tag(xml, "audioStreamMode")
                .unwrap_or("followVideoStream")
                .to_owned(),
            audio_type: get("audioType")?.to_owned(),
            sample_rate: num("sampleRate")?,
            sample_precision: tag(xml, "samplePrecision")
                .and_then(|s| s.parse().ok())
                .unwrap_or(16),
            length_per_encoder: num("lengthPerEncoder")?,
            sound_track: tag(xml, "soundTrack").unwrap_or("mono").to_owned(),
        })
    }

    /// ADPCM bytes per block, without its 4-byte header.
    pub fn block_bytes(&self) -> usize {
        (self.length_per_encoder / 2) as usize
    }

    /// New samples one block carries: two a byte. (Its header repeats
    /// the last sample before them; see [`crate::adpcm`].)
    pub fn block_samples(&self) -> usize {
        self.block_bytes() * 2
    }

    pub fn config_xml(&self, channel: u8) -> String {
        format!(
            "{XML_HEAD}<body>\n<TalkConfig version=\"1.1\">\n<channelId>{channel}</channelId>\n\
             <duplex>{}</duplex>\n<audioStreamMode>{}</audioStreamMode>\n<audioConfig>\n\
             <audioType>{}</audioType>\n<sampleRate>{}</sampleRate>\n\
             <samplePrecision>{}</samplePrecision>\n<lengthPerEncoder>{}</lengthPerEncoder>\n\
             <soundTrack>{}</soundTrack>\n</audioConfig>\n</TalkConfig>\n</body>\n",
            self.duplex,
            self.stream_mode,
            self.audio_type,
            self.sample_rate,
            self.sample_precision,
            self.length_per_encoder,
            self.sound_track
        )
    }
}

/// One ADPCM block (its 4-byte header included) in Reolink's media frame.
pub fn adpcm_frame(block: &[u8]) -> Vec<u8> {
    const MAGIC_ADPCM: u32 = 0x6277_3130; // "01wb"
    const MAGIC_ADPCM_DATA: u16 = 0x0100;
    let len = (block.len() + 4) as u16;
    let mut f = Vec::with_capacity(block.len() + 20);
    f.extend_from_slice(&MAGIC_ADPCM.to_le_bytes());
    f.extend_from_slice(&len.to_le_bytes());
    f.extend_from_slice(&len.to_le_bytes());
    f.extend_from_slice(&MAGIC_ADPCM_DATA.to_le_bytes());
    // What the Reolink client always sends here (reolink_aio PR 219).
    f.extend_from_slice(&2u16.to_le_bytes());
    f.extend_from_slice(block);
    let pad = (8 - block.len() % 8) % 8;
    f.resize(f.len() + pad, 0);
    f
}

struct Writer {
    half: OwnedWriteHalf,
}

/// A logged-in connection to one camera.
pub struct Conn {
    writer: Arc<Mutex<Writer>>,
    replies: mpsc::Receiver<Result<Msg>>,
    reader: tokio::task::JoinHandle<()>,
    crypto: Crypto,
    next_num: u16,
    pub channel: u8,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

const TIMEOUT: Duration = Duration::from_secs(10);

async fn read_msg(r: &mut OwnedReadHalf, crypto: Crypto) -> Result<Msg> {
    let mut h = [0u8; 20];
    r.read_exact(&mut h)
        .await
        .context("reading from the camera")?;
    let mut header = Header::parse(&h)?;
    if header.payload_offset.is_some() {
        let mut o = [0u8; 4];
        r.read_exact(&mut o).await?;
        header.payload_offset = Some(u32::from_le_bytes(o));
    }
    let len = header.body_len as usize;
    if len > MAX_BODY {
        bail!("the camera sent a {len}-byte message");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    let split = (header.payload_offset.unwrap_or(0) as usize).min(len);
    let mut payload = body.split_off(split);
    let mut ext = body;
    crypto.decrypt(header.channel, &mut ext);
    let binary = tag(std::str::from_utf8(&ext).unwrap_or(""), "binaryData") == Some("1");
    if !binary {
        crypto.decrypt(header.channel, &mut payload);
    }
    Ok(Msg {
        header,
        ext,
        payload,
    })
}

async fn write_msg(
    w: &mut OwnedWriteHalf,
    mut header: Header,
    crypto: Crypto,
    ext: &[u8],
    payload: &[u8],
    binary: bool,
) -> Result<()> {
    let mut ext = ext.to_vec();
    let mut payload = payload.to_vec();
    crypto.encrypt(header.channel, &mut ext);
    if !binary {
        crypto.encrypt(header.channel, &mut payload);
    }
    header.body_len = (ext.len() + payload.len()) as u32;
    if has_offset(header.class) {
        header.payload_offset = Some(ext.len() as u32);
    }
    let mut out = Vec::with_capacity(24 + header.body_len as usize);
    header.write(&mut out);
    out.extend_from_slice(&ext);
    out.extend_from_slice(&payload);
    w.write_all(&out).await.context("writing to the camera")?;
    Ok(())
}

impl Conn {
    /// Connects to `host` (port 9000) and logs in.
    pub async fn login(host: &str, user: &str, password: &str) -> Result<Conn> {
        let addr = format!("{host}:{PORT}");
        let tcp = tokio::time::timeout(TIMEOUT, TcpStream::connect(&addr))
            .await
            .with_context(|| format!("connecting to {addr}"))?
            .with_context(|| format!("connecting to {addr}"))?;
        tcp.set_nodelay(true).ok();
        let (mut r, mut w) = tcp.into_split();

        // 1. Ask for a nonce (and AES).
        let num = 0u16;
        let hello = Header {
            msg_id: MSG_LOGIN,
            body_len: 0,
            channel: 0,
            stream_type: 0,
            msg_num: num,
            code: 0xdc12,
            class: CLASS_LEGACY,
            payload_offset: None,
        };
        write_msg(&mut w, hello, Crypto::None, &[], &[], false).await?;
        let reply = tokio::time::timeout(TIMEOUT, read_msg(&mut r, Crypto::None))
            .await
            .context("the camera didn't answer the login")??;
        if reply.header.code >> 8 != 0xdd {
            bail!(
                "the camera refused to log in (code {:#06x})",
                reply.header.code
            );
        }
        // The nonce comes XOR-encrypted, whatever comes after.
        let mut body = reply.ext.clone();
        body.extend_from_slice(&reply.payload);
        let plain = std::str::from_utf8(&body).unwrap_or("");
        let nonce = match tag(plain, "nonce") {
            Some(n) => n.to_owned(),
            None => {
                xor(reply.header.channel, &mut body);
                tag(std::str::from_utf8(&body).unwrap_or(""), "nonce")
                    .context("the camera's login reply has no nonce")?
                    .to_owned()
            }
        };
        let crypto = match reply.header.code & 0xff {
            0x00 => Crypto::None,
            0x01 => Crypto::Xor,
            0x02 | 0x12 => Crypto::Aes(aes_key(&nonce, password)),
            other => bail!("the camera wants encryption {other:#04x}, which Argus doesn't know"),
        };
        debug!(?crypto, "baichuan: encryption chosen");

        // 2. Log in properly.
        let hash = |s: &str| {
            let mut h = md5_hex(&format!("{s}{nonce}"));
            h.truncate(31);
            h
        };
        let xml = format!(
            "{XML_HEAD}<body>\n<LoginUser version=\"1.1\">\n<userName>{}</userName>\n\
             <password>{}</password>\n<userVer>1</userVer>\n</LoginUser>\n\
             <LoginNet version=\"1.1\">\n<type>LAN</type>\n<udpPort>0</udpPort>\n</LoginNet>\n</body>\n",
            hash(user),
            hash(password)
        );
        let login = Header {
            msg_id: MSG_LOGIN,
            body_len: 0,
            channel: 0,
            stream_type: 0,
            msg_num: num,
            code: 0,
            class: CLASS_MODERN,
            payload_offset: Some(0),
        };
        // The login itself always goes XOR-encrypted (unless the camera
        // wants none); its reply comes in the chosen encryption.
        let login_crypto = match crypto {
            Crypto::None => Crypto::None,
            _ => Crypto::Xor,
        };
        write_msg(&mut w, login, login_crypto, &[], xml.as_bytes(), false).await?;
        let reply = tokio::time::timeout(TIMEOUT, read_msg(&mut r, crypto))
            .await
            .context("the camera didn't answer the login")??;
        if reply.header.code != 200 {
            bail!(
                "the camera refused the user name or password (code {})",
                reply.header.code
            );
        }

        let writer = Arc::new(Mutex::new(Writer { half: w }));
        let (tx, rx) = mpsc::channel(64);
        let reader = {
            let writer = writer.clone();
            tokio::spawn(async move {
                loop {
                    let m = read_msg(&mut r, crypto).await;
                    match m {
                        Ok(m) if m.header.msg_id == MSG_KEEPALIVE => {
                            let h = Header {
                                code: 200,
                                class: CLASS_MODERN,
                                payload_offset: Some(0),
                                body_len: 0,
                                ..m.header
                            };
                            let mut w = writer.lock().await;
                            if write_msg(&mut w.half, h, crypto, &[], &[], false)
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        Ok(m) => {
                            // Nobody waiting for it (a talk reply): drop it.
                            let _ = tx.try_send(Ok(m));
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                    }
                }
            })
        };
        Ok(Conn {
            writer,
            replies: rx,
            reader,
            crypto,
            next_num: 1,
            channel: 0,
        })
    }

    pub fn crypto(&self) -> Crypto {
        self.crypto
    }

    async fn send(&mut self, msg_id: u32, ext: &[u8], payload: &[u8], binary: bool) -> Result<u16> {
        let num = self.next_num;
        self.next_num = self.next_num.wrapping_add(1);
        let h = Header {
            msg_id,
            body_len: 0,
            channel: self.channel,
            stream_type: 0,
            msg_num: num,
            code: 0,
            class: CLASS_MODERN,
            payload_offset: Some(0),
        };
        let mut w = self.writer.lock().await;
        write_msg(&mut w.half, h, self.crypto, ext, payload, binary).await?;
        Ok(num)
    }

    /// Sends a message and waits for its reply.
    pub async fn call(&mut self, msg_id: u32, ext: &[u8], payload: &[u8]) -> Result<Msg> {
        let num = self.send(msg_id, ext, payload, false).await?;
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        loop {
            let m = tokio::time::timeout_at(deadline, self.replies.recv())
                .await
                .with_context(|| format!("the camera didn't answer message {msg_id}"))?
                .context("the camera hung up")??;
            if m.header.msg_num == num && m.header.msg_id == msg_id {
                return Ok(m);
            }
        }
    }

    /// Drops replies already received (talk data acknowledgements).
    fn drain(&mut self) -> Result<()> {
        while let Ok(m) = self.replies.try_recv() {
            let m = m?;
            if m.header.msg_id == MSG_TALK && m.header.code != 200 {
                bail!("the camera stopped taking audio (code {})", m.header.code);
            }
        }
        Ok(())
    }

    /// What the speaker takes.
    pub async fn talk_ability(&mut self) -> Result<AudioFormat> {
        let ext = extension(self.channel, false);
        let m = self.call(MSG_TALK_ABILITY, ext.as_bytes(), &[]).await?;
        if m.header.code != 200 {
            bail!("the camera can't talk (code {})", m.header.code);
        }
        AudioFormat::parse(m.payload_str())
    }

    /// Opens the speaker. A camera still talking from an earlier session
    /// answers 422; it's reset and asked again.
    pub async fn talk_start(&mut self, format: &AudioFormat) -> Result<()> {
        let ext = extension(self.channel, false);
        let body = format.config_xml(self.channel);
        for attempt in 0..2 {
            let m = self
                .call(MSG_TALK_CONFIG, ext.as_bytes(), body.as_bytes())
                .await?;
            match m.header.code {
                200 => return Ok(()),
                422 if attempt == 0 => {
                    self.talk_stop().await.ok();
                }
                c => bail!("the camera wouldn't open its speaker (code {c})"),
            }
        }
        unreachable!()
    }

    /// Sends ADPCM blocks (each with its 4-byte header) in one message,
    /// without waiting for the camera's answer.
    pub async fn talk_send(&mut self, blocks: &[Vec<u8>]) -> Result<()> {
        self.drain()?;
        let ext = extension(self.channel, true);
        let mut payload = Vec::new();
        for b in blocks {
            payload.extend_from_slice(&adpcm_frame(b));
        }
        self.send(MSG_TALK, ext.as_bytes(), &payload, true).await?;
        Ok(())
    }

    /// Closes the speaker.
    pub async fn talk_stop(&mut self) -> Result<()> {
        let ext = extension(self.channel, false);
        let m = self.call(MSG_TALK_RESET, ext.as_bytes(), &[]).await?;
        if m.header.code != 200 {
            bail!(
                "the camera didn't close its speaker (code {})",
                m.header.code
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_round_trip() {
        let h = Header {
            msg_id: 202,
            body_len: 99,
            channel: 0,
            stream_type: 0,
            msg_num: 7,
            code: 200,
            class: CLASS_MODERN,
            payload_offset: Some(12),
        };
        let mut b = Vec::new();
        h.write(&mut b);
        assert_eq!(b.len(), 24);
        assert_eq!(&b[..4], &[0xf0, 0xde, 0xbc, 0x0a]);
        let mut p = Header::parse(b[..20].try_into().unwrap()).unwrap();
        p.payload_offset = Some(u32::from_le_bytes(b[20..24].try_into().unwrap()));
        assert_eq!(p, h);
        let legacy = Header {
            class: CLASS_LEGACY,
            payload_offset: None,
            ..h
        };
        let mut b = Vec::new();
        legacy.write(&mut b);
        assert_eq!(b.len(), 20);
        assert!(Header::parse(&[0; 20]).is_err());
    }

    #[test]
    fn xor_is_its_own_inverse() {
        let mut b = b"<body>hello</body>".to_vec();
        xor(0, &mut b);
        assert_ne!(&b, b"<body>hello</body>");
        xor(0, &mut b);
        assert_eq!(&b, b"<body>hello</body>");
        // Channel 0: plain key.
        let mut z = [0u8; 9];
        xor(0, &mut z);
        assert_eq!(z, [0x1F, 0x2D, 0x3C, 0x4B, 0x5A, 0x69, 0x78, 0xFF, 0x1F]);
    }

    #[test]
    fn aes_round_trips_and_keys_from_nonce() {
        let k = aes_key("9E6D1FCB9E69846D", "secret");
        assert_eq!(k.len(), 16);
        assert!(
            k.iter()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
        );
        let c = Crypto::Aes(k);
        let mut b = b"<body><x>1</x></body>".to_vec();
        c.encrypt(0, &mut b);
        assert_ne!(&b, b"<body><x>1</x></body>");
        c.decrypt(0, &mut b);
        assert_eq!(&b, b"<body><x>1</x></body>");
    }

    #[test]
    fn md5_is_upper_hex() {
        assert_eq!(md5_hex(""), "D41D8CD98F00B204E9800998ECF8427E");
    }

    #[test]
    fn finds_tags() {
        let x = r#"<body><Encryption version="1.1"><type>md5</type><nonce>AB12</nonce></Encryption><nonceX>no</nonceX><e/></body>"#;
        assert_eq!(tag(x, "nonce"), Some("AB12"));
        assert_eq!(tag(x, "type"), Some("md5"));
        assert_eq!(tag(x, "e"), Some(""));
        assert_eq!(tag(x, "missing"), None);
    }

    #[test]
    fn parses_talk_ability() {
        let x = "<body><TalkAbility version=\"1.1\"><duplexList><duplex>FDX</duplex></duplexList>\
                 <audioStreamModeList><audioStreamMode>followVideoStream</audioStreamMode></audioStreamModeList>\
                 <audioConfigList><audioConfig><priority>0</priority><audioType>adpcm</audioType>\
                 <sampleRate>16000</sampleRate><samplePrecision>16</samplePrecision>\
                 <lengthPerEncoder>1024</lengthPerEncoder><soundTrack>mono</soundTrack></audioConfig>\
                 </audioConfigList></TalkAbility></body>";
        let f = AudioFormat::parse(x).unwrap();
        assert_eq!(f.audio_type, "adpcm");
        assert_eq!(f.sample_rate, 16000);
        assert_eq!(f.block_bytes(), 512);
        assert_eq!(f.block_samples(), 1024);
        let c = f.config_xml(0);
        assert!(c.contains("<lengthPerEncoder>1024</lengthPerEncoder>"));
        assert!(c.contains("<duplex>FDX</duplex>"));
    }

    #[test]
    fn frames_adpcm() {
        let block = vec![0u8; 4 + 512];
        let f = adpcm_frame(&block);
        assert_eq!(&f[..4], b"01wb");
        assert_eq!(u16::from_le_bytes([f[4], f[5]]), 520);
        assert_eq!(u16::from_le_bytes([f[8], f[9]]), 0x0100);
        assert_eq!(u16::from_le_bytes([f[10], f[11]]), 2);
        assert_eq!(f.len() % 8, 4); // 12-byte head + 516 + pad to 8 on the data
        assert_eq!(f.len(), 12 + 516 + 4);
    }
}
