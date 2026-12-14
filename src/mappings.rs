use mirajazz::{
    device::DeviceQuery,
    types::{HidDeviceInfo, ImageFormat, ImageMirroring, ImageMode, ImageRotation},
};
use openaction::Coordinates;

// Device namespace: must be unique between all the plugins, 2 characters long and match `DeviceNamespace` field in `manifest.json`
// Previously used "99" from the source project akp153, now changed to "d6" for this plugin
pub const DEVICE_NAMESPACE: &str = "d6";

pub const ROW_COUNT: usize = 3;
pub const COL_COUNT: usize = 5;
pub const KEY_COUNT: usize = ROW_COUNT * COL_COUNT;
pub const ENCODER_COUNT: usize = 0;

#[derive(Debug, Clone)]
pub enum Kind {
    AMPGD6,
    AMPGD6REV2,
}

pub const FIFINE_VID: u16 = 0x3142;
pub const AMPGD6_PID: u16 = 0x0007;
pub const AMPGD6REV2_PID: u16 = 0x0060;

pub const AMPGD6_QUERY: DeviceQuery = DeviceQuery::new(65440, 1, FIFINE_VID, AMPGD6_PID);
pub const AMPGD6REV2_QUERY: DeviceQuery = DeviceQuery::new(65440, 1, FIFINE_VID, AMPGD6REV2_PID);

pub const QUERIES: [DeviceQuery; 2] = [AMPGD6_QUERY, AMPGD6REV2_QUERY];

/// Position of a key from its coordinates, the same one that OpenDeck uses
pub fn key_position(coordinates: Coordinates) -> u8 {
    coordinates
        .row
        .saturating_mul(COL_COUNT as u8)
        .saturating_add(coordinates.column)
}

/// Returns correct image format for device kind and key
pub fn get_image_format_for_key(kind: &Kind, _key: u8) -> ImageFormat {
    // Measured on real hardware: the firmware crops larger images, smaller ones leave a gap
    let size = match kind {
        Kind::AMPGD6 => (100, 100),
        Kind::AMPGD6REV2 => (112, 112),
    };

    ImageFormat {
        mode: ImageMode::JPEG,
        size,
        rotation: ImageRotation::Rot180, // AMPGD6 needs 180° rotation
        mirror: ImageMirroring::None,  // No mirroring needed for AMPGD6
    }
}

impl Kind {
    /// Matches devices VID+PID pairs to correct kinds
    pub fn from_vid_pid(vid: u16, pid: u16) -> Option<Self> {
        match vid {
            FIFINE_VID => match pid {
                AMPGD6_PID => Some(Kind::AMPGD6),
                 AMPGD6REV2_PID => Some(Kind::AMPGD6REV2),
                _ => None,
            },
            _ => None,
        }
    }

    /// Returns protocol version for device
    pub fn protocol_version(&self) -> usize {
        match self {
            Self::AMPGD6 => 1, // Back to version 1 - the error might be related to button count or initialization
            Self::AMPGD6REV2 => 2,
        }
    }

    /// Size of the HID output reports, without the report ID. Same rule as mirajazz.
    pub fn packet_size(&self) -> usize {
        if self.protocol_version() >= 2 { 1024 } else { 512 }
    }

    /// There is no point relying on manufacturer/device names reported by the USB stack,
    /// so we return custom names for all the kinds of devices
    pub fn human_name(&self) -> &'static str {
        match &self {
            Self::AMPGD6 => "FIFINE Ampligame D6",
            Self::AMPGD6REV2 => "FIFINE Ampligame D6 Rev. 2",
        }
    }

    pub fn supports_brightness(&self) -> bool {
        match self {
            Self::AMPGD6 => true,
            Self::AMPGD6REV2 => true,
        }
    }

    pub fn supports_keepalive(&self) -> bool {
        match self {
            // The D6 sleeps when idle and swallows the first press while waking up.
            Self::AMPGD6 | Self::AMPGD6REV2 => true,
        }
    }

    pub fn known_singleton_limit(&self) -> bool {
        match self {
            Self::AMPGD6 => true,
            Self::AMPGD6REV2 => true,
        }
    }

    /// Because "v1" devices all share the same serial number, use custom suffix to be able to connect
    /// two devices with the different revisions at the same time
    pub fn id_suffix(&self) -> &'static str {
        match &self {
            Self::AMPGD6 => "AMPGD6",
            Self::AMPGD6REV2 => "AMPGD6REV2",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CandidateDevice {
    pub id: String,
    pub dev: HidDeviceInfo,
    pub kind: Kind,
}

#[cfg(test)]
mod tests {
    use super::{Kind, get_image_format_for_key};

    #[test]
    fn image_size_matches_each_revision() {
        assert_eq!(get_image_format_for_key(&Kind::AMPGD6, 0).size, (100, 100));
        assert_eq!(
            get_image_format_for_key(&Kind::AMPGD6REV2, 0).size,
            (112, 112)
        );
    }
}
