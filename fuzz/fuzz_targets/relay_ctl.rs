#![no_main]
use libfuzzer_sys::fuzz_target;
use proj::cloud::relay_host::parse_ctl;

// the relay control socket carries server json; whatever arrives parses to one message or to Other, the same each time
fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    assert_eq!(parse_ctl(text), parse_ctl(text));
});
