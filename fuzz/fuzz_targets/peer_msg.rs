#![no_main]
use proj::proto::{
    Msg,
    frame::{Decoder, Encoder, Frame, decode_msg},
    peer::ctl::In,
};
use libfuzzer_sys::fuzz_target;

// the first byte picks Signal or Peer so every input reaches them; what decodes survives a re-encode
fuzz_target!(|data: &[u8]| {
    if let Some((sel, rest)) = data.split_first() {
        let mut raw = vec![13 + (sel & 1)];
        raw.extend_from_slice(rest);
        if let Ok(m) = decode_msg(&raw) {
            assert!(matches!(m, Msg::Signal(_) | Msg::Peer(_)));
            assert!(m.validate().is_ok());
            let mut segs = Vec::new();
            Encoder::default().msg(&m, &mut |s| segs.push(s.to_vec())).expect("re-encode");
            let mut dec = Decoder::default();
            let mut got = None;
            for s in &segs {
                if let Some(Frame::Msg(x)) = dec.push(s).expect("re-decode") { got = Some(x); }
            }
            assert_eq!(got, Some(m));
        }
    }
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = In::parse(text);
    }
});
