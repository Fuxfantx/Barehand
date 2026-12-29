//! Offline, text-only previews of Office Open XML packages. OPC and XmlLite are
//! system components. Never resolve external relationships, macros or embedded media.
#![allow(unsafe_code)]

use std::fmt::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Data::Xml::XmlLite::{
    CreateXmlReader, DtdProcessing_Prohibit, IXmlReader, XmlNodeType, XmlNodeType_CDATA, XmlNodeType_Element,
    XmlNodeType_EndElement, XmlNodeType_None, XmlNodeType_Text, XmlReaderProperty_DtdProcessing,
    XmlReaderProperty_MaxElementDepth,
};
use windows::Win32::Storage::Packaging::Opc::{
    IOpcFactory, IOpcPart, IOpcPartSet, OPC_READ_DEFAULT, OPC_URI_TARGET_MODE_INTERNAL, OpcFactory,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IStream,
    STATFLAG_NONAME, STATSTG, STGM_READ, STGM_SHARE_DENY_WRITE,
};
use windows::Win32::UI::Shell::SHCreateStreamOnFileW;
use windows::core::{HSTRING, Interface, PCWSTR};

const MAX_XML: u64 = 32 * 1024 * 1024;
const MAX_HTML: usize = 4 * 1024 * 1024;
const MAX_PARTS: usize = 512;
const MAX_STRINGS: usize = 100_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    Word,
    Excel,
    Slides,
}

/// The resource filter runs even for local CSS and images. Don't construct a
/// PathBuf or open a file to decide if we own this request.
pub(super) fn format(uri: &str) -> Option<Format> {
    let (scheme, _) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let ext = uri.split(['#', '?']).next()?.rsplit_once('.')?.1;
    if ext.eq_ignore_ascii_case("docx") || ext.eq_ignore_ascii_case("docm") {
        Some(Format::Word)
    } else if ext.eq_ignore_ascii_case("xlsx") || ext.eq_ignore_ascii_case("xlsm") {
        Some(Format::Excel)
    } else if ext.eq_ignore_ascii_case("pptx") || ext.eq_ignore_ascii_case("pptm") {
        Some(Format::Slides)
    } else {
        None
    }
}

#[derive(Debug)]
pub(super) enum Error {
    Unreadable,
    TooLarge,
    Cancelled,
}
impl From<windows::core::Error> for Error {
    fn from(_: windows::core::Error) -> Self {
        Self::Unreadable
    }
}
type Result<T> = std::result::Result<T, Error>;

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

pub(super) fn render(uri: &str, kind: Format, cancel: &AtomicBool) -> Result<String> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    }
    let _apartment = Apartment;
    let path = crate::system::file_path(uri).map_err(|_| Error::Unreadable)?;
    let name = path.file_name().ok_or(Error::Unreadable)?.to_string_lossy();
    let stream =
        unsafe { SHCreateStreamOnFileW(&HSTRING::from(path.as_path()), (STGM_READ | STGM_SHARE_DENY_WRITE).0)? };
    if size(&stream)? > 128 * 1024 * 1024 {
        return Err(Error::TooLarge);
    }
    let factory: IOpcFactory = unsafe { CoCreateInstance(&OpcFactory, None, CLSCTX_INPROC_SERVER)? };
    let package = unsafe { factory.ReadPackageFromStream(&stream, OPC_READ_DEFAULT)? };
    let mut doc = Document {
        parts: unsafe { package.GetPartSet()? },
        factory,
        remaining: MAX_XML,
        cancel,
        html: String::from(HEAD),
        strings: Vec::new(),
    };
    escape(&mut doc.html, &name);
    doc.html.push_str("</title><body><main>");
    match kind {
        Format::Word => {
            let part = doc.part("/word/document.xml")?.ok_or(Error::Unreadable)?;
            doc.text(&part)?;
        }
        Format::Slides | Format::Excel => {
            if kind == Format::Excel
                && let Some(stream) = doc.part("/xl/sharedStrings.xml")?
            {
                doc.shared_strings(&stream)?;
            }
            let index = if kind == Format::Excel {
                "/xl/workbook.xml"
            } else {
                "/ppt/presentation.xml"
            };
            let manifest = doc.part(index)?.ok_or(Error::Unreadable)?;
            let pages = doc.page_order(&manifest, kind)?;
            // Resolve the package's own part URIs. The numbering of sheetN/slideN
            // is neither consecutive nor necessarily the order visible to the user.
            let rels = unsafe { manifest.GetRelationshipSet()? };
            for (i, (id, label)) in pages.into_iter().enumerate() {
                let rel = unsafe { rels.GetRelationship(&HSTRING::from(id))? };
                if unsafe { rel.GetTargetMode()? } != OPC_URI_TARGET_MODE_INTERNAL {
                    return Err(Error::Unreadable);
                }
                let uri = unsafe { rel.GetSourceUri()?.CombinePartUri(&rel.GetTargetUri()?)? };
                let part = unsafe { doc.parts.GetPart(&uri)? };
                let _ = write!(doc.html, "<section><header>{}", i + 1);
                if !label.is_empty() {
                    doc.html.push_str(" · ");
                    escape(&mut doc.html, &label);
                }
                doc.html.push_str("</header>");
                if kind == Format::Slides {
                    doc.text(&part)?;
                } else {
                    doc.sheet(&part)?;
                }
                doc.html.push_str("</section>");
            }
        }
    }
    doc.html.push_str("</main></body>");
    if doc.html.len() > MAX_HTML {
        return Err(Error::TooLarge);
    }
    Ok(doc.html)
}

fn size(stream: &IStream) -> Result<u64> {
    let mut stat = STATSTG::default();
    unsafe {
        stream.Stat(&mut stat, STATFLAG_NONAME)?;
    }
    Ok(stat.cbSize)
}

struct Document<'a> {
    factory: IOpcFactory,
    parts: IOpcPartSet,
    remaining: u64,
    cancel: &'a AtomicBool,
    html: String,
    strings: Vec<String>,
}
impl Document<'_> {
    fn part(&self, name: &str) -> Result<Option<IOpcPart>> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let uri = unsafe { self.factory.CreatePartUri(&HSTRING::from(name))? };
        if !unsafe { self.parts.PartExists(&uri)? }.as_bool() {
            return Ok(None);
        }
        Ok(Some(unsafe { self.parts.GetPart(&uri)? }))
    }

    fn page_order(&mut self, index: &IOpcPart, kind: Format) -> Result<Vec<(String, String)>> {
        let mut pages = Vec::new();
        let tag = if kind == Format::Excel { "sheet" } else { "sldId" };
        self.visit(index, |_, node, r| {
            if let Node::Start(name) = node
                && name == tag
            {
                if pages.len() >= MAX_PARTS {
                    return Err(Error::TooLarge);
                }
                let mut id = String::new();
                let mut label = String::new();
                attributes(r, |key, r| {
                    match key {
                        "id" => {
                            let mut ptr = PCWSTR::null();
                            let mut len = 0;
                            unsafe {
                                r.GetPrefix(&mut ptr, Some(&mut len))?;
                            }
                            if len > 0 {
                                id = value(r)?;
                            }
                        }
                        "name" => label = value(r)?,
                        _ => {}
                    }
                    Ok(())
                })?;
                if id.is_empty() {
                    return Err(Error::Unreadable);
                }
                pages.push((id, label));
            }
            Ok(())
        })?;
        if pages.is_empty() {
            return Err(Error::Unreadable);
        }
        Ok(pages)
    }

    fn text(&mut self, input: &IOpcPart) -> Result<()> {
        let mut in_text = false;
        let mut paragraph = false;
        self.visit(input, |doc, event, r| {
            match event {
                Node::Start("p") => {
                    doc.html.push_str("<p>");
                    paragraph = true;
                }
                Node::End("p") => {
                    doc.html.push_str("</p>");
                    paragraph = false;
                }
                Node::Start("t") if paragraph => in_text = true,
                Node::End("t") => in_text = false,
                Node::Start("br" | "cr") => doc.html.push_str("<br>"),
                Node::Start("tab") => doc.html.push('\t'),
                Node::Start("tbl") => doc.html.push_str("<table>"),
                Node::End("tbl") => doc.html.push_str("</table>"),
                Node::Start("tr") => doc.html.push_str("<tr>"),
                Node::End("tr") => doc.html.push_str("</tr>"),
                Node::Start("tc") => doc.html.push_str("<td>"),
                Node::End("tc") => doc.html.push_str("</td>"),
                Node::Text if in_text => escape(&mut doc.html, &value(r)?),
                _ => {}
            }
            Ok(())
        })
    }

    fn shared_strings(&mut self, input: &IOpcPart) -> Result<()> {
        let mut in_text = false;
        self.visit(input, |doc, event, r| {
            match event {
                Node::Start("si") => {
                    if doc.strings.len() >= MAX_STRINGS {
                        return Err(Error::TooLarge);
                    }
                    doc.strings.push(String::new());
                }
                Node::Start("t") => in_text = true,
                Node::End("t") => in_text = false,
                Node::Text if in_text => doc.strings.last_mut().ok_or(Error::Unreadable)?.push_str(&value(r)?),
                _ => {}
            }
            Ok(())
        })
    }

    fn sheet(&mut self, input: &IOpcPart) -> Result<()> {
        self.html.push_str("<table>");
        let mut column = 0;
        let mut in_text = false;
        let mut shared = false;
        self.visit(input, |doc, event, r| {
            match event {
                Node::Start("row") => {
                    column = 0;
                    doc.html.push_str("<tr>");
                }
                Node::End("row") => doc.html.push_str("</tr>"),
                Node::Start("c") => {
                    shared = false;
                    let mut target = 0;
                    attributes(r, |key, r| {
                        match key {
                            "t" => shared = value(r)? == "s",
                            "r" => {
                                for b in value(r)?.bytes().take_while(u8::is_ascii_uppercase) {
                                    target = target * 26 + usize::from(b - b'A' + 1);
                                    if target > 16384 {
                                        return Err(Error::TooLarge);
                                    }
                                }
                            }
                            _ => {}
                        }
                        Ok(())
                    })?;
                    if target > column + 1 {
                        let _ = write!(doc.html, "<td colspan=\"{}\"></td>", target - column - 1);
                    }
                    column = target.max(column + 1);
                    doc.html.push_str("<td>");
                }
                Node::End("c") => doc.html.push_str("</td>"),
                Node::Start("v" | "t") => in_text = true,
                Node::End("v" | "t") => in_text = false,
                Node::Text if in_text => {
                    let val = value(r)?;
                    let text = if shared {
                        doc.strings
                            .get(val.parse::<usize>().map_err(|_| Error::Unreadable)?)
                            .ok_or(Error::Unreadable)?
                            .as_str()
                    } else {
                        &val
                    };
                    if text.len() > MAX_HTML - doc.html.len().min(MAX_HTML) {
                        return Err(Error::TooLarge);
                    }
                    escape(&mut doc.html, text);
                }
                _ => {}
            }
            Ok(())
        })?;
        self.html.push_str("</table>");
        Ok(())
    }

    fn visit(
        &mut self,
        input: &IOpcPart,
        mut f: impl FnMut(&mut Self, Node<'_>, &IXmlReader) -> Result<()>,
    ) -> Result<()> {
        let stream = unsafe { input.GetContentStream()? };
        self.remaining = self.remaining.checked_sub(size(&stream)?).ok_or(Error::TooLarge)?;
        let reader = unsafe {
            let mut raw = std::ptr::null_mut();
            CreateXmlReader(&IXmlReader::IID, &mut raw, None)?;
            IXmlReader::from_raw(raw)
        };
        unsafe {
            reader.SetProperty(
                XmlReaderProperty_DtdProcessing.0 as u32,
                Some(DtdProcessing_Prohibit.0 as isize),
            )?;
            reader.SetProperty(XmlReaderProperty_MaxElementDepth.0 as u32, Some(128))?;
            reader.SetInput(&stream)?;
        }
        let mut key = [0u8; 24];
        let mut kind: XmlNodeType = XmlNodeType_None;
        loop {
            let hr = unsafe { reader.Read(Some(&mut kind)) };
            hr.ok()?;
            if hr.0 != 0 {
                break;
            }
            if self.cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.html.len() > MAX_HTML {
                return Err(Error::TooLarge);
            }
            if kind == XmlNodeType_Element {
                let name = name(&reader, &mut key)?;
                let empty = unsafe { reader.IsEmptyElement() }.as_bool();
                f(self, Node::Start(name), &reader)?;
                if empty {
                    f(self, Node::End(name), &reader)?;
                }
            } else if kind == XmlNodeType_EndElement {
                f(self, Node::End(name(&reader, &mut key)?), &reader)?;
            } else if kind == XmlNodeType_Text || kind == XmlNodeType_CDATA {
                f(self, Node::Text, &reader)?;
            }
        }
        Ok(())
    }
}

enum Node<'a> {
    Start(&'a str),
    End(&'a str),
    Text,
}
fn attributes(reader: &IXmlReader, mut visit: impl FnMut(&str, &IXmlReader) -> Result<()>) -> Result<()> {
    let mut key = [0u8; 24];
    let mut hr = unsafe { reader.MoveToFirstAttribute() };
    while hr.0 == 0 {
        visit(name(reader, &mut key)?, reader)?;
        hr = unsafe { reader.MoveToNextAttribute() };
    }
    hr.ok()?;
    unsafe {
        reader.MoveToElement()?;
    }
    Ok(())
}

// All tag names we consume are short ASCII. A long or non-ASCII name is simply
// unknown, and no XmlLite-owned pointer survives reader movement.
fn name<'a>(r: &IXmlReader, key: &'a mut [u8; 24]) -> Result<&'a str> {
    let mut ptr = PCWSTR::null();
    let mut len = 0;
    unsafe {
        r.GetLocalName(&mut ptr, Some(&mut len))?;
    }
    if len == 0 || len as usize > key.len() || ptr.is_null() {
        return Ok("");
    }
    let text = unsafe { std::slice::from_raw_parts(ptr.0, len as usize) };
    for (b, &v) in key.iter_mut().zip(text) {
        if v > 127 {
            return Ok("");
        }
        *b = v as u8;
    }
    Ok(std::str::from_utf8(&key[..text.len()]).unwrap_or_default())
}

fn value(r: &IXmlReader) -> Result<String> {
    let mut ptr = PCWSTR::null();
    let mut len = 0;
    unsafe {
        r.GetValue(&mut ptr, Some(&mut len))?;
    }
    if len == 0 {
        return Ok(String::new());
    }
    if ptr.is_null() || len as usize > MAX_HTML {
        return Err(Error::TooLarge);
    }
    // XmlLite owns the value until the next movement of the reader.
    Ok(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(ptr.0, len as usize)
    }))
}
fn escape(html: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            _ => html.push(c),
        }
    }
}
const HEAD: &str = r#"<!doctype html><meta charset=utf-8><meta name=viewport content="width=device-width,initial-scale=1"><style>
:root{color-scheme:light dark;font:15px/1.6 'Segoe UI Variable',system-ui,sans-serif;background:color-mix(in srgb,CanvasText 4%,Canvas);color:CanvasText}
main{max-width:56rem;margin:auto;padding:clamp(16px,5vw,56px);background:Canvas;border-radius:12px}body{margin:clamp(0px,3vw,24px)}p{white-space:pre-wrap;overflow-wrap:anywhere;margin:.55em 0;min-height:1em}section+section{border-top:1px solid GrayText;margin-top:2em}header{color:GrayText;font-size:.86em;margin:.8rem 0}section>p:first-of-type{font-size:1.35rem;font-weight:600}table{border-collapse:collapse;font-variant-numeric:tabular-nums}td{border:1px solid color-mix(in srgb,CanvasText 20%,Canvas);padding:.25em .65em;white-space:pre-wrap;min-width:2em}td p{margin:0}tr:hover{background:color-mix(in srgb,CanvasText 5%,Canvas)}
</style><title>"#;
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use windows::Win32::Storage::Packaging::Opc::{OPC_COMPRESSION_NORMAL, OPC_WRITE_DEFAULT};
    use windows::Win32::System::Com::{STGM_CREATE, STGM_SHARE_EXCLUSIVE, STGM_WRITE};
    use windows::core::w;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    impl Fixture {
        fn new(kind: &str, parts: &[(&str, &str)]) -> Self {
            let path = std::env::temp_dir().join(format!("barehand # 中文 100% {}.{kind}", std::process::id()));
            write_package(&path, parts).unwrap();
            Self(path)
        }
        fn url(&self) -> String {
            crate::system::path_url(&self.0).unwrap()
        }
        fn page(&self) -> Result<String> {
            let url = self.url();
            render(&url, format(&url).unwrap(), &AtomicBool::new(false))
        }
    }

    fn write_package(path: &Path, parts: &[(&str, &str)]) -> windows::core::Result<()> {
        // Generate in-process using the same Windows packaging runtime, no checked-in binary.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            let _apartment = Apartment;
            let factory: IOpcFactory = CoCreateInstance(&OpcFactory, None, CLSCTX_INPROC_SERVER)?;
            let package = factory.CreatePackage()?;
            let set = package.GetPartSet()?;
            for &(name, xml) in parts {
                let uri = factory.CreatePartUri(&HSTRING::from(name))?;
                let part = set.CreatePart(&uri, w!("application/xml"), OPC_COMPRESSION_NORMAL)?;
                let stream = part.GetContentStream()?;
                let mut written = 0;
                stream
                    .Write(xml.as_ptr().cast(), xml.len() as u32, Some(&mut written))
                    .ok()?;
                assert_eq!(written, xml.len() as u32);
                if name == "/xl/workbook.xml" || name == "/ppt/presentation.xml" {
                    let rels = part.GetRelationshipSet()?;
                    for id in [1, 7] {
                        let target = if name.starts_with("/xl/") {
                            format!("/xl/worksheets/sheet{id}.xml")
                        } else {
                            format!("/ppt/slides/slide{id}.xml")
                        };
                        let target_uri = factory.CreatePartUri(&HSTRING::from(target))?;
                        rels.CreateRelationship(
                            &HSTRING::from(format!("rId{id}")),
                            w!("https://example.invalid/part"),
                            &target_uri,
                            OPC_URI_TARGET_MODE_INTERNAL,
                        )?;
                    }
                }
            }
            let output = SHCreateStreamOnFileW(
                &HSTRING::from(path),
                (STGM_CREATE | STGM_WRITE | STGM_SHARE_EXCLUSIVE).0,
            )?;
            factory.WritePackageToStream(&package, OPC_WRITE_DEFAULT, &output)?;
            Ok(())
        }
    }

    #[test]
    fn preview_word_keeps_paragraph_and_table_text_but_no_active_markup() {
        let doc = Fixture::new(
            "docx",
            &[(
                "/word/document.xml",
                r#"<w:document xmlns:w="word"><w:body><w:p><w:r><w:t>文档 &amp; &lt;script&gt;</w:t><w:br/><w:t>next</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>one</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#,
            )],
        );
        let page = doc.page().unwrap();
        assert!(page.contains("<p>文档 &amp; &lt;script&gt;<br>next</p>"));
        assert!(page.contains("<td><p>one</p></td>"));
        assert!(!page.contains("<script>"));
        assert!(page.contains("# 中文 100%"));
        assert!(matches!(
            render(&doc.url(), Format::Word, &AtomicBool::new(true)),
            Err(Error::Cancelled)
        ));
    }

    #[test]
    fn preview_workbook_tracks_shared_text_gaps_and_manifest_order() {
        let doc = Fixture::new(
            "xlsx",
            &[
                (
                    "/xl/workbook.xml",
                    r#"<workbook xmlns:r="rel"><sheets><sheet name="北 &amp; 南" r:id="rId7"/><sheet name="West" r:id="rId1"/></sheets></workbook>"#,
                ),
                (
                    "/xl/sharedStrings.xml",
                    r#"<sst><si><r><t>Hi</t></r><r><t>表</t></r></si></sst>"#,
                ),
                (
                    "/xl/worksheets/sheet1.xml",
                    r#"<sheet><row><c t="inlineStr" r="A1"><is><t>Done</t></is></c></row></sheet>"#,
                ),
                (
                    "/xl/worksheets/sheet7.xml",
                    r#"<sheet><row><c t="s" r="A1"><v>0</v></c><c r="C1"><v>42</v></c></row></sheet>"#,
                ),
            ],
        );
        let page = doc.page().unwrap();
        assert!(page.contains("北 &amp; 南"));
        assert!(page.find("Hi表").unwrap() < page.find("Done").unwrap());
        assert!(page.contains(r#"<td>Hi表</td><td colspan="1"></td><td>42</td>"#));
    }

    #[test]
    fn preview_slides_follow_internal_relationships_not_numeric_filenames() {
        let doc = Fixture::new(
            "pptx",
            &[
                (
                    "/ppt/presentation.xml",
                    r#"<p:presentation xmlns:p="ppt" xmlns:r="rel"><p:sldIdLst><p:sldId id="42" r:id="rId7"/><p:sldId id="43" r:id="rId1"/></p:sldIdLst></p:presentation>"#,
                ),
                (
                    "/ppt/slides/slide1.xml",
                    r#"<sld><p><r><t>Last slide</t></r></p></sld>"#,
                ),
                (
                    "/ppt/slides/slide7.xml",
                    r#"<sld><p><r><t>First slide</t></r></p></sld>"#,
                ),
            ],
        );
        let page = doc.page().unwrap();
        assert!(page.find("First slide").unwrap() < page.find("Last slide").unwrap());
    }

    #[test]
    fn preview_rejects_dtd_and_only_handles_local_office_documents() {
        let doc = Fixture::new(
            "docm",
            &[(
                "/word/document.xml",
                r#"<!DOCTYPE doc [<!ENTITY test "invalid">]><doc><p><t>&test;</t></p></doc>"#,
            )],
        );
        assert!(matches!(doc.page(), Err(Error::Unreadable)));
        assert_eq!(format("file:///C:/a.DOCX?mode=1#part"), Some(Format::Word));
        assert_eq!(format("https://example.org/a.docx"), None);
        assert_eq!(format("file:///C:/a.docx.html"), None);
    }
}
