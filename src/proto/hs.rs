use super::{Name, PROTO};
use serde::{Deserialize, Serialize};

pub const PATTERN_PAIR: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";
pub const PATTERN_RESUME: &str = "Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s";
pub const PSK_PAIR: usize = 3;
pub const PSK_RESUME: usize = 2;
pub const HS_MSG_MAX: usize = 8_192;
pub const PAIR_TIMEOUT_S: u64 = 120;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HsMode {
    Pair = 3,
    Resume = 4,
}
impl HsMode {
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            3 => Some(Self::Pair),
            4 => Some(Self::Resume),
            _ => None,
        }
    }

    // the classical pair and resume modes of proj before protocol 3
    pub fn is_legacy(b: u8) -> bool {
        matches!(b, 1 | 2)
    }
}

pub fn prologue(mode: HsMode) -> [u8; 11] {
    let mut p = *b"proj/3\0\0\0\0\0";
    p[8] = mode as u8;
    p[9..11].copy_from_slice(&PROTO.to_le_bytes());
    p
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    Host,
    Guest,
    // a machine of a project reaching another for exec and shared files; no sync host or guest accepts it
    Peer,
}

// the most a key approved on a relay host may do there, whatever its roster role
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Ceiling {
    Viewer,
    Editor,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct HsHello {
    pub proto: u16,
    pub role: Role,
    pub name: Name,
    // a guest without a pinned host key asks the host to show the pairing code
    pub verify: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum PairStep {
    HostAccepted,
    GuestConfirmed,
    Rejected,
    // host to guest: the host is prompting, so show the code
    Verify,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prologue_binds_mode_and_proto() {
        let p = prologue(HsMode::Pair);
        let r = prologue(HsMode::Resume);
        assert_ne!(p, r);
        assert_eq!(&p[..8], b"proj/3\0\0");
        assert_eq!(p[8], 3);
        assert_eq!(r[8], 4);
        assert_eq!(u16::from_le_bytes([p[9], p[10]]), PROTO);
        assert_eq!(PROTO, 3);
        assert_eq!(HsMode::from_u8(p[8]), Some(HsMode::Pair));
        assert_eq!(HsMode::from_u8(r[8]), Some(HsMode::Resume));
        for b in [0u8, 1, 2, 5, 255] {
            assert_eq!(HsMode::from_u8(b), None);
        }
        assert!(HsMode::is_legacy(1) && HsMode::is_legacy(2));
        assert!(!HsMode::is_legacy(3) && !HsMode::is_legacy(4) && !HsMode::is_legacy(0));
    }

    #[test]
    fn hello_fits_the_payload_bound() {
        let h = HsHello {
            proto: PROTO,
            role: Role::Guest,
            name: Name::new(&"n".repeat(crate::proto::NAME_MAX)).unwrap(),
            verify: true,
        };
        let raw = postcard::to_stdvec(&h).unwrap();
        assert!(raw.len() <= crate::crypto::kem::HELLO_MAX, "{}", raw.len());
        assert_eq!(postcard::from_bytes::<HsHello>(&raw).unwrap(), h);
    }

    #[test]
    fn verify_step_is_appended() {
        assert_eq!(postcard::to_stdvec(&PairStep::Rejected).unwrap(), [2]);
        assert_eq!(postcard::to_stdvec(&PairStep::Verify).unwrap(), [3]);
        assert!(Ceiling::Viewer < Ceiling::Editor);
    }
}
