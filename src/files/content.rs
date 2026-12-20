//! An encrypted file looks like noise. One that starts as a known format, or as text, is not encrypted.

/// Enough to see every signature below.
pub const HEAD: usize = 512;

/// Never under 3 bytes, or an encrypted file would start with one by chance.
const SIGNATURES: [(usize, &[u8]); 52] = [
    // images
    (0, b"\x89PNG"),
    (0, b"\xff\xd8\xff"),
    (0, b"GIF8"),
    (0, b"II*\0"),
    (0, b"MM\0*"),
    (0, b"\0\0\x01\0"),
    (0, b"8BPS"),
    (0, b"\0\0\0\x0cJXL "),
    (0, b"\0\0\0\x0cjP  "),
    // films and sounds
    (4, b"ftyp"),
    (4, b"moov"),
    (0, b"RIFF"),
    (0, b"FORM"),
    (0, b"\x1a\x45\xdf\xa3"),
    (0, b"OggS"),
    (0, b"fLaC"),
    (0, b"ID3"),
    (0, b"MThd"),
    (0, b"FLV\x01"),
    (0, b"#!AMR"),
    (0, b"caff"),
    (0, b"\x30\x26\xb2\x75"),
    (0, b"\0\0\x01\xba"),
    (0, b"\0\0\x01\xb3"),
    // archives
    (0, b"PK\x03\x04"),
    (0, b"PK\x05\x06"),
    (0, b"\x1f\x8b\x08"),
    (0, b"BZh"),
    (0, b"\xfd7zXZ"),
    (0, b"7z\xbc\xaf"),
    (0, b"Rar!"),
    (0, b"\x28\xb5\x2f\xfd"),
    (0, b"\x04\x22\x4d\x18"),
    (257, b"ustar"),
    // documents
    (0, b"%PDF"),
    (0, b"%!PS"),
    (0, b"{\\rtf"),
    (0, b"\xd0\xcf\x11\xe0"),
    (0, b"SQLite format"),
    (0, b"\xef\xbb\xbf"),
    // programs
    (0, b"\x7fELF"),
    (0, b"\xfe\xed\xfa\xce"),
    (0, b"\xfe\xed\xfa\xcf"),
    (0, b"\xce\xfa\xed\xfe"),
    (0, b"\xcf\xfa\xed\xfe"),
    (0, b"\xca\xfe\xba\xbe"),
    (0, b"\0asm"),
    (0, b"dex\n"),
    // fonts
    (0, b"wOFF"),
    (0, b"wOF2"),
    (0, b"OTTO"),
    (0, b"\0\x01\0\0"),
];

/// Noise has a chance in ten billion to pass for a text of this length.
const MIN_TEXT: usize = 24;

/// `head` is the start of the file, or all of it when it is shorter than [`HEAD`].
pub fn is_readable(head: &[u8]) -> bool {
    let is_text = |byte: &u8| matches!(byte, b'\t' | b'\n' | b'\r' | b' '..=b'~');
    let has = |(at, signature): &(usize, &[u8])| {
        head.get(*at..)
            .is_some_and(|rest| rest.starts_with(signature))
    };
    SIGNATURES.iter().any(has) || (head.len() >= MIN_TEXT && head.iter().all(is_text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_an_encrypted_file_from_the_others() {
        let mut tar = [0; HEAD];
        tar[257..262].copy_from_slice(b"ustar");
        let readable: [&[u8]; 7] = [
            b"\x89PNG\r\n\x1a\n....",
            b"\xff\xd8\xff\xe0\0\x10JFIF",
            b"\0\0\0\x20ftypisom",
            b"%PDF-1.7",
            b"<!doctype html><script>alert(1)</script>",
            b"aGVsbG8gd29ybGQsIGFnYWluIGFuZCBhZ2Fpbg==",
            &tar,
        ];
        for head in readable {
            assert!(is_readable(head), "{}", String::from_utf8_lossy(head));
        }
        // the shortest file is one byte and the tag of its encryption
        assert!(!is_readable(b"0123456789abcdefg"));
        for seed in 0..10_000u32 {
            let noise: Vec<u8> = (0..16u8)
                .flat_map(|i| {
                    let block = [&seed.to_be_bytes()[..], &[i]].concat();
                    <sha2::Sha256 as sha2::Digest>::digest(block).to_vec()
                })
                .collect();
            assert!(!is_readable(&noise));
        }
    }

    #[test]
    fn no_signature_is_found_by_chance() {
        for (at, signature) in SIGNATURES {
            assert!(signature.len() >= 3 && at + signature.len() <= HEAD);
        }
    }
}
