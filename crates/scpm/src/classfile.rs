//! JVM `.class` bytecode inspection helpers for discovering main classes.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Scans compiled `.class` files in `dir` for classes with `public static void main(String[])`.
pub(crate) fn scan_main_classes(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in ignore::WalkBuilder::new(dir).standard_filters(false).build().flatten() {
        let p = entry.path();
        if p.extension().is_none_or(|e| e != "class")
            || p.file_name().is_some_and(|n| n.to_string_lossy().contains("-info"))
        {
            continue;
        }
        if let Some(name) = fs::read(p).ok().and_then(|b| class_main(&b)) {
            found.push(name);
        }
    }
    found.sort();
    found
}

/// The class's binary name if it has `public static void main(String[])`.
fn class_main(b: &[u8]) -> Option<String> {
    struct Cursor<'a> {
        b: &'a [u8],
        i: usize,
    }
    impl<'a> Cursor<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let s = self.b.get(self.i..self.i + n)?;
            self.i += n;
            Some(s)
        }
        fn u2(&mut self) -> Option<u16> {
            self.take(2).map(|s| u16::from_be_bytes([s[0], s[1]]))
        }
        fn u4(&mut self) -> Option<u32> {
            self.take(4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        }
        fn skip_attributes(&mut self) -> Option<()> {
            for _ in 0..self.u2()? {
                self.take(2)?;
                let len = self.u4()? as usize;
                self.take(len)?;
            }
            Some(())
        }
    }
    let mut c = Cursor { b, i: 0 };
    if c.u4()? != 0xCAFE_BABE {
        return None;
    }
    c.take(4)?;
    let count = c.u2()?;
    let mut utf8: HashMap<u16, &[u8]> = HashMap::new();
    let mut classes: HashMap<u16, u16> = HashMap::new();
    let mut idx = 1u16;
    while idx < count {
        let tag = c.take(1)?[0];
        match tag {
            1 => {
                let len = c.u2()? as usize;
                utf8.insert(idx, c.take(len)?);
            }
            7 => {
                let name = c.u2()?;
                classes.insert(idx, name);
            }
            3 | 4 | 9 | 10 | 11 | 12 | 17 | 18 => {
                c.take(4)?;
            }
            5 | 6 => {
                c.take(8)?;
                idx += 1;
            }
            8 | 16 | 19 | 20 => {
                c.take(2)?;
            }
            15 => {
                c.take(3)?;
            }
            _ => return None,
        }
        idx += 1;
    }
    let _access = c.u2()?;
    let this = c.u2()?;
    c.take(2)?;
    let interfaces = c.u2()? as usize;
    c.take(2 * interfaces)?;
    for _ in 0..c.u2()? {
        c.take(6)?;
        c.skip_attributes()?;
    }
    let mut has_main = false;
    for _ in 0..c.u2()? {
        let flags = c.u2()?;
        let name = c.u2()?;
        let desc = c.u2()?;
        c.skip_attributes()?;
        if flags & 0x0009 == 0x0009
            && utf8.get(&name) == Some(&&b"main"[..])
            && utf8.get(&desc) == Some(&&b"([Ljava/lang/String;)V"[..])
        {
            has_main = true;
        }
    }
    if !has_main {
        return None;
    }
    let name = utf8.get(classes.get(&this)?)?;
    Some(modified_utf8(name)?.replace('/', "."))
}

/// Decodes a class file's modified UTF-8 (JVMS §4.4.7): one to three bytes per UTF-16 unit,
/// `C0 80` for NUL, and supplementary characters as surrogate pairs of three bytes each.
pub(crate) fn modified_utf8(bytes: &[u8]) -> Option<String> {
    let mut units: Vec<u16> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let cont = |b: Option<&u8>| b.filter(|b| *b & 0xC0 == 0x80).map(|b| u16::from(*b & 0x3F));
    while i < bytes.len() {
        let b = bytes[i];
        if b & 0x80 == 0 && b != 0 {
            units.push(u16::from(b));
            i += 1;
        } else if b & 0xE0 == 0xC0 {
            units.push((u16::from(b & 0x1F) << 6) | cont(bytes.get(i + 1))?);
            i += 2;
        } else if b & 0xF0 == 0xE0 {
            units.push((u16::from(b & 0x0F) << 12) | (cont(bytes.get(i + 1))? << 6) | cont(bytes.get(i + 2))?);
            i += 3;
        } else {
            return None;
        }
    }
    String::from_utf16(&units).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_private_main_class_is_discovered() {
        let mut class_bytes = Vec::new();
        let push_u16 = |buf: &mut Vec<u8>, v: u16| buf.extend_from_slice(&v.to_be_bytes());
        let push_utf8 = |buf: &mut Vec<u8>, s: &str| {
            buf.push(1);
            buf.extend_from_slice(&(s.len() as u16).to_be_bytes());
            buf.extend_from_slice(s.as_bytes());
        };
        class_bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        push_u16(&mut class_bytes, 0);
        push_u16(&mut class_bytes, 52);
        push_u16(&mut class_bytes, 7); // 6 constant pool entries (1..=6)
        push_utf8(&mut class_bytes, "pkg/App");
        class_bytes.push(7);
        push_u16(&mut class_bytes, 1);
        push_utf8(&mut class_bytes, "java/lang/Object");
        class_bytes.push(7);
        push_u16(&mut class_bytes, 3);
        push_utf8(&mut class_bytes, "main");
        push_utf8(&mut class_bytes, "([Ljava/lang/String;)V");

        let header_end = class_bytes.len();
        push_u16(&mut class_bytes, 0x0020); // ACC_SUPER only (package-private class)
        push_u16(&mut class_bytes, 2); // this_class
        push_u16(&mut class_bytes, 4); // super_class
        push_u16(&mut class_bytes, 0); // interfaces_count
        push_u16(&mut class_bytes, 0); // fields_count
        push_u16(&mut class_bytes, 1); // methods_count
        push_u16(&mut class_bytes, 0x0009); // ACC_PUBLIC | ACC_STATIC
        push_u16(&mut class_bytes, 5); // main
        push_u16(&mut class_bytes, 6); // ([Ljava/lang/String;)V
        push_u16(&mut class_bytes, 0); // method attributes_count
        push_u16(&mut class_bytes, 0); // class attributes_count

        assert_eq!(class_main(&class_bytes).as_deref(), Some("pkg.App"));

        // Dropping ACC_STATIC on `main` must still reject the method.
        let method_flags_offset = header_end + 12;
        class_bytes[method_flags_offset..method_flags_offset + 2].copy_from_slice(&0x0001u16.to_be_bytes());
        assert_eq!(class_main(&class_bytes), None);
    }

    #[test]
    fn class_names_are_modified_utf8() {
        assert_eq!(modified_utf8(b"a/b/Main").as_deref(), Some("a/b/Main"));
        assert_eq!(modified_utf8("é/Ünï".as_bytes()).as_deref(), Some("é/Ünï"));
        // U+1F600 as a surrogate pair, three bytes each (not 4-byte UTF-8).
        assert_eq!(modified_utf8(&[0xED, 0xA0, 0xBD, 0xED, 0xB8, 0x80]).as_deref(), Some("😀"));
        assert_eq!(modified_utf8(&[0xC0, 0x80]).as_deref(), Some("\0"));
        assert_eq!(modified_utf8(&[0xF0, 0x9F, 0x98, 0x80]), None, "4-byte UTF-8 isn't modified UTF-8");
    }
}
