use anyhow::{Context as _, Result, bail, ensure};
use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
use std::ops::Range;

#[derive(Debug)]
pub enum Document {
    Text(TextFile),
    Binary,
}

#[derive(Debug)]
pub struct TextFile {
    pub text: String,
    pub encoding: &'static Encoding,
    pub bom: Vec<u8>,
}

impl TextFile {
    pub fn encode(&self, text: &str) -> Result<Vec<u8>> {
        let mut data = self.bom.clone();
        if self.encoding == UTF_16LE || self.encoding == UTF_16BE {
            for unit in text.encode_utf16() {
                let bytes = if self.encoding == UTF_16LE {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                };
                data.extend_from_slice(&bytes);
            }
        } else {
            let (bytes, _, lossy) = self.encoding.encode(text);
            ensure!(
                !lossy,
                "Text cannot be represented in {}",
                self.encoding.name()
            );
            data.extend_from_slice(&bytes);
        }
        Ok(data)
    }
}

pub fn decode(bytes: &[u8]) -> Document {
    let (encoding, offset) = if let Some(bom) = Encoding::for_bom(bytes) {
        bom
    } else if bytes.contains(&0) {
        return Document::Binary;
    } else if std::str::from_utf8(bytes).is_ok() {
        (UTF_8, 0)
    } else {
        let mut detector = chardetng::EncodingDetector::new();
        detector.feed(bytes, true);
        (detector.guess(Some(b"jp"), true), 0)
    };
    let Some(data) = bytes.get(offset..) else {
        return Document::Binary;
    };
    let Some(text) = encoding.decode_without_bom_handling_and_without_replacement(data) else {
        return Document::Binary;
    };
    if text
        .chars()
        .any(|character| character < ' ' && !matches!(character, '\r' | '\n' | '\t' | '\u{c}'))
    {
        return Document::Binary;
    }
    let file = TextFile {
        text: text.into_owned(),
        encoding,
        bom: bytes.get(..offset).unwrap_or_default().to_vec(),
    };
    if file
        .encode(&file.text)
        .is_ok_and(|encoded| encoded == bytes)
    {
        Document::Text(file)
    } else {
        Document::Binary
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TextHunk {
    pub base: Range<usize>,
    pub working: Range<usize>,
}

pub fn normalize_endings(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

// Zed's displayed hunk offsets are in UTF-8 with normalized line endings. The file
// can have a BOM, a different encoding or even mixed line endings on disk.
fn original_range(text: &str, range: Range<usize>) -> Result<Range<usize>> {
    ensure!(range.start <= range.end, "Invalid change range");
    let mut start = None;
    let mut position = 0;
    let mut bytes = text.bytes().enumerate().peekable();
    let mut end = 0;
    while position < range.end {
        let (offset, byte) = bytes.next().context("The change is outside the file")?;
        if position == range.start {
            start = Some(offset);
        }
        if byte == b'\r' && matches!(bytes.peek(), Some((_, b'\n'))) {
            bytes.next();
        }
        end = bytes.peek().map_or(text.len(), |(offset, _)| *offset);
        position += 1;
    }
    let result = start.unwrap_or(end)..end;
    ensure!(
        text.get(result.clone()).is_some(),
        "Change splits a character"
    );
    Ok(result)
}

fn ending(text: &str) -> Option<&'static str> {
    let start = text.find(['\r', '\n'])?;
    match text.get(start..)?.as_bytes() {
        [b'\r', b'\n', ..] => Some("\r\n"),
        [b'\r', ..] => Some("\r"),
        _ => Some("\n"),
    }
}

pub fn replace_hunk(old: &[u8], new: &[u8], hunk: TextHunk) -> Result<Vec<u8>> {
    let (Document::Text(old), Document::Text(new)) = (decode(old), decode(new)) else {
        bail!("Partial revert requires losslessly decoded text");
    };
    let base = original_range(&old.text, hunk.base)?;
    let working = original_range(&new.text, hunk.working)?;
    ensure!(!base.is_empty() || !working.is_empty(), "Empty change");
    let original = old.text.get(base).context("Invalid BASE change")?;
    let current = new
        .text
        .get(working.clone())
        .context("Invalid working change")?;
    let terminator = ending(current)
        .or_else(|| ending(&new.text))
        .or_else(|| ending(original))
        .unwrap_or("\n");
    let replacement = normalize_endings(original).replace('\n', terminator);
    let mut restored = new.text.clone();
    restored.replace_range(working, &replacement);
    new.encode(&restored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_displayed_offsets_to_mixed_endings_without_touching_other_changes() -> Result<()> {
        let base = b"one\ntwo\nthree\nfour\n";
        let working = b"ONE\r\ntwo\nTHREE\r\nfour\r\n";
        assert_eq!(
            replace_hunk(
                base,
                working,
                TextHunk {
                    base: 8..14,
                    working: 8..14
                }
            )?,
            b"ONE\r\ntwo\nthree\r\nfour\r\n"
        );
        assert_eq!(
            replace_hunk(
                b"x\n",
                b"x\r\nextra",
                TextHunk {
                    base: 2..2,
                    working: 2..7
                }
            )?,
            b"x\r\n"
        );
        assert_eq!(
            replace_hunk(
                b"x\nlast\n",
                b"x\r\n",
                TextHunk {
                    base: 2..7,
                    working: 2..2
                }
            )?,
            b"x\r\nlast\r\n"
        );
        assert!(
            replace_hunk(
                b"x",
                b"y",
                TextHunk {
                    base: 0..2,
                    working: 0..1
                }
            )
            .is_err()
        );
        assert!(
            replace_hunk(
                "語".as_bytes(),
                b"y",
                TextHunk {
                    base: 0..2,
                    working: 0..1
                }
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn preserves_encoding_and_terminators() -> Result<()> {
        for encoding in [UTF_8, UTF_16LE, encoding_rs::SHIFT_JIS] {
            let file = TextFile {
                text: String::new(),
                encoding,
                bom: if encoding == UTF_16LE {
                    vec![0xff, 0xfe]
                } else {
                    Vec::new()
                },
            };
            let base = file.encode("文字コードのテストです\r\nA\r\nB\r\nC")?;
            let local = file.encode("文字コードのテストです\r\nD\r\nB\r\nE")?;
            assert_eq!(
                replace_hunk(&base, &local, {
                    let start = "文字コードのテストです\nA\nB\n".len();
                    TextHunk {
                        base: start..start + 1,
                        working: start..start + 1,
                    }
                })?,
                file.encode("文字コードのテストです\r\nD\r\nB\r\nC")?
            );
        }
        assert!(
            replace_hunk(
                &[0],
                b"test",
                TextHunk {
                    base: 0..0,
                    working: 0..4
                }
            )
            .is_err()
        );
        Ok(())
    }
}
