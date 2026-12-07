//! Validates downloaded firmware images: `cargo run --example check_firmware -- *.bin`
use mchose_core::firmware::Image;

fn main() {
    for path in std::env::args().skip(1) {
        let result =
            std::fs::read(&path).map_err(|e| e.to_string()).and_then(|d| Image::parse(d).map_err(|e| e.to_string()));
        match result {
            Ok(i) => {
                println!("{path}: {} {} {} {} ({} bytes)", i.cmedia_model, i.cmedia_guid, i.target, i.version, i.size())
            }
            Err(e) => println!("{path}: {e}"),
        }
    }
}
