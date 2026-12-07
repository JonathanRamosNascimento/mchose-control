//! Firmware updates: MCHOSE's public catalogue, image validation and the transfer.
//!
//! Everything here mirrors MCHOSE's own online updater ("MCHOSE Online OTA Tool"), down
//! to the path the data takes: **both** the receiver and the headset are updated through
//! the 2.4 GHz receiver, never through the headset's cable. On top of what the official
//! tool does, an image is only accepted if its checksums, model, target and version are
//! the expected ones. See `docs/PROTOCOL.md`.

use std::collections::HashMap;
use std::io;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::protocol::{self, FirmwareTarget, FirmwareVersion, OtaStatus, PAYLOAD_LEN};

const BASE_URL: &str = "https://cdn.mchose.com.cn/OTA/PC/prod/otaFile/";
const CATALOG_FILE: &str = "otaConfig_prod.json";
const MAX_CATALOG_BYTES: usize = 1 << 20;
const MAX_IMAGE_BYTES: usize = 8 << 20;

/// Lowest headset battery level accepted to start an update.
pub const MIN_BATTERY: u8 = 30;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("não foi possível baixar do servidor da MCHOSE: {0}")]
    Download(String),
    #[error("catálogo de firmware em formato inesperado: {0}")]
    Catalog(String),
    #[error("arquivo de firmware recusado: {0}")]
    Image(&'static str),
    #[error("o dispositivo não entrou em modo de atualização")]
    NotReady,
    #[error("o dispositivo parou de responder durante a transferência")]
    Stalled,
    #[error("o dispositivo recusou o firmware")]
    Rejected,
    #[error("o firmware foi enviado, mas o dispositivo não confirmou a gravação")]
    Unconfirmed,
    #[error("a comunicação caiu durante a transferência: {0}")]
    Io(#[from] io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

/// A model that can be updated over HID. The others (V9, S9 PRO) have no such firmware.
#[derive(Debug, PartialEq, Eq)]
pub struct Model {
    name: &'static str,
    /// Identity embedded in the images of both the receiver and the headset.
    cmedia_model: &'static str,
    cmedia_guid: &'static str,
    /// Oldest versions that understand the update commands.
    min_receiver: u32,
    min_headset: u32,
}

const MODELS: [Model; 2] = [
    Model {
        name: "MCHOSE V9 PRO",
        cmedia_model: "CM2025_gaming",
        cmedia_guid: "64F07C8F09F64A4EA181CC509BCD5D82",
        min_receiver: 8,
        min_headset: 29,
    },
    Model {
        name: "MCHOSE G9 PRO",
        cmedia_model: "G9_Gaming",
        cmedia_guid: "64F07C8F09F64A4EA181CC509BCD5K53",
        min_receiver: 6,
        min_headset: 25,
    },
];

impl Model {
    /// Looks a model up by USB product string, of either link.
    pub fn find(product_name: &str) -> Option<&'static Model> {
        let name = protocol::model_name(product_name);
        MODELS.iter().find(|m| m.name.eq_ignore_ascii_case(name))
    }

    /// Whether the installed version is recent enough to be updated over HID.
    pub fn can_update(&self, target: FirmwareTarget, installed: FirmwareVersion) -> bool {
        installed.value()
            >= match target {
                FirmwareTarget::Receiver => self.min_receiver,
                FirmwareTarget::Headset => self.min_headset,
            }
    }
}

// ---------------------------------------------------------------------------
// Catalogue
// ---------------------------------------------------------------------------

/// Firmware published by MCHOSE, per model.
#[derive(Debug, Clone)]
pub struct Catalog(HashMap<String, serde_json::Value>);

#[derive(Debug, Deserialize)]
struct Product {
    dir: String,
    #[serde(default)]
    headset: Vec<Entry>,
    #[serde(default)]
    dongle: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    latest_version: String,
    file_name: String,
}

/// A published firmware newer than the installed one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub target: FirmwareTarget,
    pub version: FirmwareVersion,
    url: String,
}

impl Catalog {
    /// Downloads the current catalogue (blocking).
    pub fn fetch() -> Result<Self> {
        // The CDN caches for months; MCHOSE's own tool defeats it with a changing query.
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
        Self::parse(&download(&format!("{BASE_URL}{CATALOG_FILE}?t={now}"), MAX_CATALOG_BYTES)?)
    }

    pub fn parse(json: &[u8]) -> Result<Self> {
        serde_json::from_slice(json).map(Self).map_err(|e| Error::Catalog(e.to_string()))
    }

    /// The update for the installed firmware, or `None` if it is up to date.
    ///
    /// Versions come in lines told apart by their first digit (`0036` and `1015` are the
    /// Chinese and international V9 PRO headsets): an update never crosses them.
    pub fn update_for(
        &self,
        model: &Model,
        target: FirmwareTarget,
        installed: FirmwareVersion,
    ) -> Result<Option<Release>> {
        let Some(product) = self.0.get(&format!("{} PID{}", model.name, protocol::PRODUCT_ID)) else {
            return Ok(None);
        };
        let product = Product::deserialize(product).map_err(|e| Error::Catalog(e.to_string()))?;
        let (dir, entries) = match target {
            FirmwareTarget::Headset => ("headset", &product.headset),
            FirmwareTarget::Receiver => ("dongle", &product.dongle),
        };
        let newest = entries
            .iter()
            .filter_map(|e| Some((FirmwareVersion::parse(&e.latest_version)?, e)))
            .filter(|(v, _)| v.raw[0] == installed.raw[0] && v.value() > installed.value())
            .max_by_key(|(v, _)| v.value());
        let Some((version, entry)) = newest else { return Ok(None) };
        for part in [&product.dir, &entry.file_name] {
            if part.starts_with('.') || !part.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
                return Err(Error::Catalog(format!("nome de arquivo inválido: {part:?}")));
            }
        }
        let url = format!("{BASE_URL}{}/{dir}/{}", product.dir, entry.file_name);
        Ok(Some(Release { target, version, url }))
    }
}

impl Release {
    /// Downloads and validates the image (blocking).
    pub fn download(&self, model: &Model) -> Result<Image> {
        let image = Image::parse(download(&self.url, MAX_IMAGE_BYTES)?)?;
        image.check(model, self.target, self.version)?;
        Ok(image)
    }
}

fn download(url: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let out = Command::new("curl")
        .args(["--fail", "--silent", "--show-error", "--proto", "=https", "--connect-timeout", "10"])
        .args(["--max-time", "120", "--max-filesize", &max_bytes.to_string(), "--", url])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::Download(format!("curl: {e}")))?;
    if !out.status.success() {
        return Err(Error::Download(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    Ok(out.stdout)
}

// ---------------------------------------------------------------------------
// Image
// ---------------------------------------------------------------------------

/// A firmware image ("AOTA" container) whose checksums were verified.
///
/// ```text
/// 0x00 "AOTA"            0x10 u16 directory offset   directory entry (32 B):
/// 0x04 u32 header CRC    0x12 u16 data offset          0x00 name (12 B, NUL padded)
/// 0x08 u16 version       0x14 u32 file size            0x10 u32 offset
/// 0x0a u16 header size   0x18 u32 data CRC             0x14 u32 size
/// 0x0c u16 file count    0x40 version name             0x1c u32 CRC
/// ```
/// All little-endian, CRC-32 as in zlib. `ota.xml` describes what the image is for.
#[derive(Clone)]
pub struct Image {
    data: Vec<u8>,
    pub target: FirmwareTarget,
    pub version: FirmwareVersion,
    pub cmedia_model: String,
    pub cmedia_guid: String,
}

impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Image({} {} {}, {} bytes)", self.cmedia_model, self.target, self.version, self.data.len())
    }
}

impl Image {
    pub fn parse(data: Vec<u8>) -> Result<Self> {
        const TRUNCATED: Error = Error::Image("arquivo incompleto");
        let u16_at = |o: usize| data.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
        let u32_at = |o: usize| data.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));

        if !data.starts_with(b"AOTA") {
            return Err(Error::Image("não é um firmware MCHOSE"));
        }
        if u32_at(0x14).ok_or(TRUNCATED)? as usize != data.len() {
            return Err(TRUNCATED);
        }
        let header_size = u16_at(0x0A).ok_or(TRUNCATED)?;
        let body = u16_at(0x12).ok_or(TRUNCATED)?;
        let header = data.get(8..header_size).ok_or(TRUNCATED)?;
        let content = data.get(body..).ok_or(TRUNCATED)?;
        if Some(crc32(header)) != u32_at(4) || Some(crc32(content)) != u32_at(0x18) {
            return Err(Error::Image("soma de verificação incorreta"));
        }

        let directory = u16_at(0x10).ok_or(TRUNCATED)?;
        let xml = (0..u16_at(0x0C).ok_or(TRUNCATED)?)
            .map(|i| directory + i * 32)
            .find(|&e| data.get(e..e + 12).is_some_and(|n| n.starts_with(b"ota.xml\0")))
            .and_then(|e| Some((u32_at(e + 0x10)? as usize, u32_at(e + 0x14)? as usize)))
            .and_then(|(offset, size)| data.get(offset..offset.checked_add(size)?))
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or(Error::Image("descrição ausente"))?;
        let tag = |name: &str| {
            let (_, rest) = xml.split_once(&format!("<{name}>"))?;
            Some(rest.split_once(&format!("</{name}>"))?.0.trim())
        };
        let field = |name| tag(name).ok_or(Error::Image("descrição incompleta"));
        let version = field("version_code")?;
        let version = version
            .strip_prefix("0x")
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .ok_or(Error::Image("versão ilegível"))?;
        let target = match field("cmedia_tx")? {
            "y" => FirmwareTarget::Receiver,
            "n" => FirmwareTarget::Headset,
            _ => return Err(Error::Image("destino desconhecido")),
        };
        let (cmedia_model, cmedia_guid) = (field("cmedia_model")?.to_string(), field("cmedia_guid")?.to_string());
        Ok(Self { target, version: FirmwareVersion { raw: version.to_be_bytes() }, cmedia_model, cmedia_guid, data })
    }

    /// Makes sure this is the image of `model`, for `target`, with the announced version.
    pub fn check(&self, model: &Model, target: FirmwareTarget, version: FirmwareVersion) -> Result<()> {
        if self.cmedia_model != model.cmedia_model || self.cmedia_guid != model.cmedia_guid {
            return Err(Error::Image("é de outro modelo de headset"));
        }
        if self.target != target {
            return Err(Error::Image("receptor e headset trocados"));
        }
        if self.version != version {
            return Err(Error::Image("a versão não é a anunciada"));
        }
        Ok(())
    }

    pub fn size(&self) -> usize {
        self.data.len()
    }
}

/// CRC-32 (IEEE 802.3), as in zlib.
fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut bit = 0;
            while bit < 8 {
                c = if c & 1 == 1 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
                bit += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    !data.iter().fold(!0, |c, &b| (c >> 8) ^ TABLE[((c ^ b as u32) & 0xFF) as usize])
}

// ---------------------------------------------------------------------------
// Transfer
// ---------------------------------------------------------------------------

/// Raw frame I/O with the receiver.
pub trait Transport {
    fn write(&self, frame: &[u8]) -> io::Result<()>;
    /// Next input frame, or `None` after `timeout`.
    fn read(&self, timeout: Duration) -> io::Result<Option<Vec<u8>>>;
}

/// How long to wait for the device at each step.
#[derive(Debug, Clone, Copy)]
struct Timeouts {
    ready: Duration,
    resume: Duration,
    result: Duration,
}

const TIMEOUTS: Timeouts =
    Timeouts { ready: Duration::from_secs(5), resume: Duration::from_secs(30), result: Duration::from_secs(20) };

/// Sends an image to the device, reporting progress in percent. Blocks until the device
/// confirms it. Nothing is written before the device says it is ready.
pub fn install(link: &impl Transport, image: &Image, progress: impl FnMut(u8)) -> Result<()> {
    transfer(link, image, progress, TIMEOUTS)
}

fn transfer(link: &impl Transport, image: &Image, mut progress: impl FnMut(u8), t: Timeouts) -> Result<()> {
    // Discard notifications that predate the update.
    while link.read(Duration::ZERO)?.is_some() {}

    link.write(&protocol::ota_enter_frame(image.target))?;
    match wait_status(link, t.ready, |s| !matches!(s, OtaStatus::Pause | OtaStatus::Resume))? {
        Some(OtaStatus::Ready) => {}
        Some(_) => return Err(Error::Rejected),
        None => return Err(Error::NotReady),
    }

    let total = image.data.len();
    let mut sent = 0;
    let mut last = None;
    for chunk in image.data.chunks(PAYLOAD_LEN) {
        // React to everything the device has said so far before sending more.
        while let Some(frame) = link.read(Duration::ZERO)? {
            let mut status = protocol::parse_ota_status(&frame);
            if status == Some(OtaStatus::Pause) {
                status = wait_status(link, t.resume, |s| s != OtaStatus::Pause)?;
                if status.is_none() {
                    return Err(Error::Stalled);
                }
            }
            match status {
                Some(OtaStatus::Failed) => return Err(Error::Rejected),
                Some(OtaStatus::Succeeded) => return Ok(()),
                _ => {}
            }
        }
        link.write(&protocol::ota_data_frame(chunk))?;
        sent += chunk.len();
        let percent = (sent * 100 / total) as u8;
        if last.replace(percent) != Some(percent) {
            progress(percent);
        }
    }

    match wait_status(link, t.result, |s| matches!(s, OtaStatus::Succeeded | OtaStatus::Failed)) {
        Ok(Some(OtaStatus::Succeeded)) => Ok(()),
        Ok(Some(_)) => Err(Error::Rejected),
        // The device may restart before its confirmation gets through.
        Ok(None) | Err(_) => Err(Error::Unconfirmed),
    }
}

/// Waits for a status accepted by `wanted`, ignoring every other report.
fn wait_status(
    link: &impl Transport,
    timeout: Duration,
    wanted: impl Fn(OtaStatus) -> bool,
) -> io::Result<Option<OtaStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Some(s) = link.read(left)?.and_then(|f| protocol::parse_ota_status(&f)).filter(|s| wanted(*s)) {
            return Ok(Some(s));
        }
        if left.is_zero() {
            return Ok(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    use super::*;

    const V9: &Model = &MODELS[0];

    fn v(s: &str) -> FirmwareVersion {
        FirmwareVersion::parse(s).unwrap()
    }

    /// The V9 PRO / G9 PRO part of the catalogue as published on 2026-12-02.
    fn catalog() -> Catalog {
        Catalog::parse(
            br#"{
            "MCHOSE G9 PRO PID14429": {"dir": "G9Pro",
                "headset": [{"type": null, "latestVersion": "0026", "importantVersion": "", "fileName": "0026.bin"}],
                "dongle": [{"type": null, "latestVersion": "0007", "importantVersion": "", "fileName": "0007.bin"}]},
            "MCHOSE V9 PRO PID14429": {"dir": "V9Pro",
                "headset": [{"type": "0", "latestVersion": "0036", "importantVersion": "", "fileName": "0036.bin"},
                            {"type": "1", "latestVersion": "1015", "importantVersion": "", "fileName": "1015.bin"}],
                "dongle": [{"type": null, "latestVersion": "0013", "importantVersion": "", "fileName": "0013_b0ab57.bin"}]},
            "SOME FUTURE DEVICE": {"layout": "unknown"}
        }"#,
        )
        .unwrap()
    }

    #[test]
    fn crc32_matches_zlib() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn finds_updates_within_the_same_version_line() {
        let c = catalog();
        let find = |t, installed| c.update_for(V9, t, v(installed)).unwrap().map(|r| (r.version.to_string(), r.url));
        let url = |f: &str| format!("https://cdn.mchose.com.cn/OTA/PC/prod/otaFile/V9Pro/{f}");

        assert_eq!(find(FirmwareTarget::Headset, "0029"), Some(("0036".into(), url("headset/0036.bin"))));
        assert_eq!(find(FirmwareTarget::Headset, "1002"), Some(("1015".into(), url("headset/1015.bin"))));
        assert_eq!(find(FirmwareTarget::Receiver, "0008"), Some(("0013".into(), url("dongle/0013_b0ab57.bin"))));
        // Up to date, or newer than what is published.
        assert_eq!(find(FirmwareTarget::Headset, "0036"), None);
        assert_eq!(find(FirmwareTarget::Headset, "1015"), None);
        assert_eq!(find(FirmwareTarget::Receiver, "0014"), None);
        // A line that is not published.
        assert_eq!(find(FirmwareTarget::Headset, "2001"), None);
    }

    #[test]
    fn refuses_suspicious_file_names() {
        for name in ["../../x.bin", "a/b.bin", "x.bin?y", ".hidden"] {
            let json = format!(
                r#"{{"MCHOSE V9 PRO PID14429": {{"dir": "V9Pro", "headset": [{{"latestVersion": "0036", "fileName": "{name}"}}]}}}}"#
            );
            let c = Catalog::parse(json.as_bytes()).unwrap();
            assert!(matches!(c.update_for(V9, FirmwareTarget::Headset, v("0029")), Err(Error::Catalog(_))), "{name}");
        }
    }

    #[test]
    fn models_are_found_on_both_links() {
        assert_eq!(Model::find("MCHOSE V9 PRO"), Some(V9));
        assert_eq!(Model::find("MCHOSE V9 PRO HEADSET"), Some(V9));
        assert_eq!(Model::find("MCHOSE V9"), None);
        assert!(V9.can_update(FirmwareTarget::Headset, v("1015")));
        assert!(!V9.can_update(FirmwareTarget::Headset, v("0012")));
        assert!(!V9.can_update(FirmwareTarget::Receiver, v("0007")));
    }

    /// Builds a container laid out like the real ones.
    fn build(tx: &str, guid: &str, version_code: u32, payload_len: usize) -> Vec<u8> {
        let xml = format!(
            "<?xml version='1.0' encoding='UTF-8'?>\n<ota_firmware>\n<firmware_version>\n\
             <cmedia_model>CM2025_gaming</cmedia_model>\n<version_code>{version_code:#010x}</version_code>\n\
             <cmedia_tx>{tx}</cmedia_tx>\n<cmedia_guid>{guid}</cmedia_guid>\n</firmware_version>\n</ota_firmware>"
        );
        let mut d = vec![0u8; 0x400];
        d.extend_from_slice(xml.as_bytes());
        d.extend((0..payload_len).map(|i| i as u8));
        let total = d.len() as u32;
        d[..4].copy_from_slice(b"AOTA");
        for (offset, value) in [(0x08, 0x100u16), (0x0A, 0x400), (0x0C, 1), (0x10, 0x200), (0x12, 0x400)] {
            d[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        }
        d[0x200..0x207].copy_from_slice(b"ota.xml");
        for (offset, value) in [(0x14, total), (0x210, 0x400), (0x214, xml.len() as u32)] {
            d[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let content = crc32(&d[0x400..]);
        d[0x18..0x1C].copy_from_slice(&content.to_le_bytes());
        let header = crc32(&d[8..0x400]);
        d[4..8].copy_from_slice(&header.to_le_bytes());
        d
    }

    #[test]
    fn validates_images() {
        let good = build("n", V9.cmedia_guid, 0x0100_0105, 500);
        let image = Image::parse(good.clone()).unwrap();
        assert_eq!((image.target, image.version), (FirmwareTarget::Headset, v("1015")));
        assert!(image.check(V9, FirmwareTarget::Headset, v("1015")).is_ok());
        assert!(image.check(V9, FirmwareTarget::Receiver, v("1015")).is_err());
        assert!(image.check(V9, FirmwareTarget::Headset, v("0036")).is_err());
        assert!(image.check(&MODELS[1], FirmwareTarget::Headset, v("1015")).is_err());

        // Any flipped bit or missing byte is caught, wherever it is.
        for at in [0, 5, 0x40, 0x210, 0x420, good.len() - 1] {
            let mut bad = good.clone();
            bad[at] ^= 0x10;
            assert!(Image::parse(bad).is_err(), "byte {at:#x}");
        }
        for len in [0, 3, 0x15, 0x300, good.len() - 1] {
            assert!(Image::parse(good[..len].to_vec()).is_err(), "length {len:#x}");
        }
        assert!(Image::parse(b"<html>not found</html>".to_vec()).is_err());
    }

    /// Simulated device: `script` maps the number of data frames received so far to the
    /// notifications it sends at that point.
    struct Fake {
        script: Vec<(usize, Vec<&'static [u8]>)>,
        inbox: RefCell<VecDeque<Vec<u8>>>,
        entered: RefCell<Option<[u8; 3]>>,
        received: RefCell<Vec<u8>>,
        frames: Cell<usize>,
        paused: Cell<bool>,
    }

    const READY: &[u8] = &[0x55, 2, 1, 0];
    const PAUSE: &[u8] = &[0x55, 0x60, 0xFF];
    const RESUME: &[u8] = &[0x55, 0x60, 0];
    const OK: &[u8] = &[0x55, 1, 1, 0];
    const FAIL: &[u8] = &[0x55, 1, 0, 0];
    const BATTERY: &[u8] = &[0x55, 0x65, 80, 2];

    impl Fake {
        fn new(script: Vec<(usize, Vec<&'static [u8]>)>) -> Self {
            Self {
                script,
                inbox: RefCell::new(VecDeque::from([OK.to_vec()])), // Stale: must be ignored.
                entered: RefCell::new(None),
                received: RefCell::new(Vec::new()),
                frames: Cell::new(0),
                paused: Cell::new(false),
            }
        }

        fn run(&self, image: &Image) -> (Result<()>, Vec<u8>) {
            let ms = Duration::from_millis;
            let mut seen = Vec::new();
            let t = Timeouts { ready: ms(20), resume: ms(20), result: ms(20) };
            (transfer(self, image, |p| seen.push(p), t), seen)
        }
    }

    impl Transport for Fake {
        fn write(&self, frame: &[u8]) -> io::Result<()> {
            assert_eq!(frame.len(), 64);
            if frame[0] == protocol::REPORT_OTA_DATA {
                assert!(self.entered.borrow().is_some(), "data before entering update mode");
                assert!(!self.paused.get(), "data while paused");
                self.received.borrow_mut().extend_from_slice(&frame[1..]);
                self.frames.set(self.frames.get() + 1);
            } else {
                *self.entered.borrow_mut() = Some([frame[0], frame[1], frame[2]]);
            }
            let now = self.frames.get();
            for (_, sent) in self.script.iter().filter(|(at, _)| *at == now) {
                self.paused.set(sent.contains(&PAUSE));
                self.inbox.borrow_mut().extend(sent.iter().map(|f| f.to_vec()));
            }
            Ok(())
        }

        fn read(&self, timeout: Duration) -> io::Result<Option<Vec<u8>>> {
            let frame = self.inbox.borrow_mut().pop_front();
            match &frame {
                Some(f) if f == RESUME => self.paused.set(false),
                None => std::thread::sleep(timeout),
                _ => {}
            }
            Ok(frame)
        }
    }

    fn image() -> Image {
        Image::parse(build("n", V9.cmedia_guid, 0x306, 1000)).unwrap()
    }

    #[test]
    fn transfers_the_whole_image_honouring_flow_control() {
        let image = image();
        let frames = image.size().div_ceil(63);
        let dev = Fake::new(vec![
            (0, vec![BATTERY, READY]),
            (3, vec![PAUSE, BATTERY, RESUME]),
            (9, vec![PAUSE, RESUME]),
            (frames, vec![BATTERY, OK]),
        ]);
        let (result, progress) = dev.run(&image);
        result.unwrap();
        assert_eq!(*dev.entered.borrow(), Some([0x55, 0x55, 1]));
        assert_eq!(dev.frames.get(), frames);
        assert_eq!(dev.received.borrow()[..image.size()], image.data);
        assert!(dev.received.borrow()[image.size()..].iter().all(|&b| b == 0));
        assert!(progress.is_sorted() && progress.last() == Some(&100));
    }

    #[test]
    fn sends_nothing_unless_the_device_is_ready() {
        for (script, not_ready) in [(vec![], true), (vec![(0, vec![FAIL])], false)] {
            let dev = Fake::new(script);
            let (result, progress) = dev.run(&image());
            match result {
                Err(Error::NotReady) => assert!(not_ready),
                Err(Error::Rejected) => assert!(!not_ready),
                other => panic!("unexpected {other:?}"),
            }
            assert_eq!((dev.frames.get(), progress.len()), (0, 0));
        }
    }

    #[test]
    fn reports_failures_during_and_after_the_transfer() {
        let image = image();
        let frames = image.size().div_ceil(63);

        let dev = Fake::new(vec![(0, vec![READY]), (4, vec![FAIL])]);
        assert!(matches!(dev.run(&image).0, Err(Error::Rejected)));
        assert_eq!(dev.frames.get(), 4);

        let dev = Fake::new(vec![(0, vec![READY]), (4, vec![PAUSE])]);
        assert!(matches!(dev.run(&image).0, Err(Error::Stalled)));
        assert_eq!(dev.frames.get(), 4);

        let dev = Fake::new(vec![(0, vec![READY]), (4, vec![PAUSE, FAIL])]);
        assert!(matches!(dev.run(&image).0, Err(Error::Rejected)));

        let dev = Fake::new(vec![(0, vec![READY]), (frames, vec![FAIL])]);
        assert!(matches!(dev.run(&image).0, Err(Error::Rejected)));

        let dev = Fake::new(vec![(0, vec![READY])]);
        assert!(matches!(dev.run(&image).0, Err(Error::Unconfirmed)));
        assert_eq!(dev.frames.get(), frames);
    }
}
