#![no_main]
use libfuzzer_sys::fuzz_target;
use proj::crypto::kem::{
    CONFIRM_LEN, IkInit, IkPrefix, IkResp, XxFinal, XxInit, XxResp, decode_confirm,
};

// every splitter takes fixed-width fields in order; what it accepts must encode back to the same bytes
fuzz_target!(|data: &[u8]| {
    if let Some(m) = XxInit::decode(data) {
        assert_eq!(data.len(), XxInit::LEN);
        assert_eq!(m.encode(), data);
    }
    if let Some(m) = XxResp::decode(data) {
        assert_eq!(m.encode(), data);
    }
    if let Some(m) = XxFinal::decode(data) {
        assert_eq!(m.encode(), data);
    }
    if let Some(m) = IkInit::decode(data) {
        assert_eq!(m.encode(), data);
    }
    if let Some(m) = IkResp::decode(data) {
        assert_eq!(m.encode(), data);
    }
    if let Some((p, rest)) = IkPrefix::split(data) {
        assert!(!rest.is_empty());
        let mut back = p.encode();
        assert_eq!(back.len(), IkPrefix::LEN);
        back.extend_from_slice(rest);
        assert_eq!(back, data);
    }
    if let Some(n) = decode_confirm(data) {
        assert_eq!(data.len(), CONFIRM_LEN);
        assert_eq!(&n[..], data);
    }
});
