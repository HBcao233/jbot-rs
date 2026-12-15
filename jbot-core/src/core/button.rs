/// FNV-1a hash
#[allow(dead_code)]
pub const fn const_hash(s: &str) -> [u8; 4] {
    let mut hash: u32 = 0x811c9dc5;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u32;
        hash = hash.wrapping_mul(0x01000193);
        i += 1;
    }
    hash.to_le_bytes()
}

pub struct IdRecord {
    pub text: &'static str,
    pub hash: [u8; 4],
    pub file: &'static str,
    pub line: u32,
}

#[linkme::distributed_slice]
pub static ID_RECORDS: [IdRecord];

#[macro_export]
macro_rules! id {
    ($text:expr) => {{
        const HASH: [u8; 4] = ::jbot_core::core::button::const_hash($text);

        #[cfg(test)]
        #[linkme::distributed_slice(::jbot_core::core::button::ID_RECORDS)]
        static _RECORD: ::jbot_core::core::button::IdRecord = ::jbot_core::core::button::IdRecord {
            text: $text,
            hash: HASH,
            file: file!(),
            line: line!(),
        };

        HASH
    }};
}

/// The test must be runned at the crate which used the [`id`] macro,
/// please add this code to your main.rs:
///
/// ```
/// #[cfg(test)]
/// mod tests {
///     #[test]
///     fn check_button_id_collisions() {
///         jbot_core::core::button::check_button_id_collisions();
///     }
/// }
/// ```
pub fn check_button_id_collisions() {
    use std::collections::HashMap;

    let mut map = HashMap::new();
    
    println!("id records count: {}", ID_RECORDS.len());
    for record in ID_RECORDS {
        if let Some(existing_record) = map.insert(record.hash, record) {
            if existing_record.text != record.text {
                panic!(
                    "Found ids with same hash:\n\
                    id1: \"{}\" in {}:{}\n\
                    id2: \"{}\" in {}:{}",
                    record.text,
                    record.file,
                    record.line,
                    existing_record.text,
                    existing_record.file,
                    existing_record.line,
                );
            }
        }
    }
}
