use std::fmt::Write;

use covalence_lib_error::snafu::Snafu;
use qrcodegen::{DataTooLong, QrCode, QrCodeEcc, QrSegment, Version};
use serde::Serialize;

use crate::{Tag, TagError};

const QUIET: i32 = 4;

/// The exact QR error correction level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum Ecc {
    /// Low error correction.
    L,
    /// Medium error correction.
    #[default]
    M,
    /// Quartile error correction.
    Q,
    /// High error correction.
    H,
}

impl From<Ecc> for QrCodeEcc {
    fn from(value: Ecc) -> Self {
        match value {
            Ecc::L => Self::Low,
            Ecc::M => Self::Medium,
            Ecc::Q => Self::Quartile,
            Ecc::H => Self::High,
        }
    }
}

/// QR dimensions and single-segment capacity at the requested error correction level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Budget {
    /// Number of bytes in the canonical tag.
    pub payload_bytes: usize,
    /// The exact version used for the tag.
    pub version: u8,
    /// The matrix width and height before adding the quiet zone.
    pub modules: i32,
    /// The chosen level, without automatic upgrades.
    pub ecc: Ecc,
    /// The configured ceiling on versions.
    pub max_version: u8,
    /// Byte-mode capacity at the ceiling.
    pub byte_capacity: usize,
    /// Alphanumeric-mode capacity at the ceiling, for comparison.
    pub alphanumeric_capacity: usize,
}

/// An invalid tag or QR budget.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum RenderError {
    /// The tag failed canonical encoding.
    #[snafu(context(false), display("{source}"))]
    Tag {
        /// The tag validation failure.
        source: TagError,
    },
    /// The version ceiling is outside 1 through 40.
    #[snafu(display("QR version must be between 1 and 40"))]
    Version,
    /// The canonical text exceeds the byte-mode capacity.
    #[snafu(display(
        "{bytes} bytes exceed QR version {version} {ecc:?} capacity of {capacity} bytes"
    ))]
    Budget {
        /// The canonical text length in bytes.
        bytes: usize,
        /// The requested ceiling on QR versions.
        version: u8,
        /// The requested level.
        ecc: Ecc,
        /// The maximum byte-mode payload.
        capacity: usize,
    },
}

/// A QR matrix encoding the canonical tag in byte mode.
pub struct Symbol {
    code: QrCode,
    budget: Budget,
}

impl Symbol {
    /// Encode a tag using the smallest version within the requested budget.
    pub fn new(tag: &Tag, ecc: Ecc, max_version: u8) -> Result<Self, RenderError> {
        if !(1..=40).contains(&max_version) {
            return Err(RenderError::Version);
        }
        let text = tag.encode()?;
        let ceiling = Version::new(max_version);
        let (byte_capacity, alphanumeric_capacity) = capacities(ceiling, ecc);
        let code = QrCode::encode_segments_advanced(
            &[QrSegment::make_bytes(text.as_bytes())],
            ecc.into(),
            Version::MIN,
            ceiling,
            None,
            false,
        )
        .map_err(|_| RenderError::Budget {
            bytes: text.len(),
            version: max_version,
            ecc,
            capacity: byte_capacity,
        })?;
        let budget = Budget {
            payload_bytes: text.len(),
            version: code.version().value(),
            modules: code.size(),
            ecc,
            max_version,
            byte_capacity,
            alphanumeric_capacity,
        };
        Ok(Self { code, budget })
    }

    /// Return the measured dimensions and capacity of this encoding.
    pub fn budget(&self) -> Budget {
        self.budget
    }

    /// Return whether a module is dark. Coordinates outside the matrix are light.
    pub fn dark(&self, x: i32, y: i32) -> bool {
        self.code.get_module(x, y)
    }

    /// Render a black-on-white SVG with a four-module quiet zone.
    pub fn svg(&self) -> String {
        let size = self.code.size() + 2 * QUIET;
        let mut svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" shape-rendering=\"crispEdges\">\n<rect width=\"100%\" height=\"100%\" fill=\"white\"/>\n<path fill=\"black\" d=\""
        );
        for y in 0..self.code.size() {
            for x in 0..self.code.size() {
                if self.dark(x, y) {
                    write!(svg, "M{} {}h1v1h-1z", x + QUIET, y + QUIET).unwrap();
                }
            }
        }
        svg.push_str("\"/>\n</svg>\n");
        svg
    }

    /// Render doubled ASCII cells or UTF-8 half-blocks with a quiet zone.
    ///
    /// Use a dark foreground on a light background for scanning.
    pub fn terminal(&self, ascii: bool) -> String {
        let end = self.code.size() + QUIET;
        let mut out = String::new();
        for y in (-QUIET..end).step_by(if ascii { 1 } else { 2 }) {
            for x in -QUIET..end {
                let upper = self.dark(x, y);
                if ascii {
                    out.push_str(if upper { "##" } else { "  " });
                } else {
                    out.push(match (upper, self.dark(x, y + 1)) {
                        (true, true) => '█',
                        (true, false) => '▀',
                        (false, true) => '▄',
                        (false, false) => ' ',
                    });
                }
            }
            out.push('\n');
        }
        out
    }
}

fn capacities(version: Version, ecc: Ecc) -> (usize, usize) {
    // The probe fits the character-count field but exceeds data capacity at
    // every fixed version. The encoder reports data bits before adding ECC.
    let n = version.value();
    let probe = if n < 10 { 255 } else { 2954 };
    let Err(DataTooLong::DataOverCapacity(_, bits)) = QrCode::encode_segments_advanced(
        &[QrSegment::make_bytes(&vec![0; probe])],
        ecc.into(),
        version,
        version,
        None,
        false,
    ) else {
        unreachable!("capacity probe must exceed QR data capacity")
    };
    let bytes = (bits - 4 - if n < 10 { 8 } else { 16 }) / 8;
    let alpha_bits = bits
        - 4
        - if n < 10 {
            9
        } else if n < 27 {
            11
        } else {
            13
        };
    let alpha = alpha_bits / 11 * 2 + usize::from(alpha_bits % 11 >= 6);
    (bytes, alpha)
}
