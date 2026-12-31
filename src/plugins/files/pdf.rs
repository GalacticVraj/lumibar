//! PDF pages as pictures, drawn by Windows' own renderer (Windows.Data.Pdf): previews appear at
//! once, without starting Edge's PDF viewer for every file.

use windows::core::{Result, HSTRING};
use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Storage::StorageFile;
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};

fn open(path: &str) -> Result<PdfDocument> {
    let f = StorageFile::GetFileFromPathAsync(&HSTRING::from(path))?.get()?;
    PdfDocument::LoadFromFileAsync(&f)?.get()
}

/// How many pages, and the first one's height ÷ width (the others are laid out like it until
/// they load). Err for a locked or broken file.
pub(super) fn info(path: &str) -> Result<(u32, f32)> {
    let d = open(path)?;
    let n = d.PageCount()?;
    let s = d.GetPage(0)?.Size()?;
    Ok((n, if s.Width > 0.0 { s.Height / s.Width } else { 1.414 }))
}

/// Page `i` as PNG, about `width` pixels wide.
pub(super) fn page(path: &str, i: u32, width: u32) -> Result<Vec<u8>> {
    let p = open(path)?.GetPage(i)?;
    let o = PdfPageRenderOptions::new()?;
    o.SetDestinationWidth(width.clamp(64, 2400))?;
    let s = InMemoryRandomAccessStream::new()?;
    p.RenderWithOptionsToStreamAsync(&s, &o)?.get()?;
    let n = s.Size()? as u32;
    let r = DataReader::CreateDataReader(&s.GetInputStreamAt(0)?)?;
    r.LoadAsync(n)?.get()?;
    let mut b = vec![0u8; n as usize];
    r.ReadBytes(&mut b)?;
    Ok(b)
}

#[cfg(test)]
mod tests {
    #[test]
    fn draws_a_page_and_refuses_junk() {
        let d = std::env::temp_dir().join(format!("lumi-pdf-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        // The smallest page there is; the offsets are rebuilt by the reader.
        let mut pdf = String::from("%PDF-1.4\n");
        let mut at = Vec::new();
        for o in ["1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n", "2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n", "3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]>>endobj\n"] {
            at.push(pdf.len());
            pdf += o;
        }
        let x = pdf.len();
        pdf += "xref\n0 4\n0000000000 65535 f \n";
        at.iter().for_each(|a| pdf += &format!("{a:010} 00000 n \n"));
        pdf += &format!("trailer<</Size 4/Root 1 0 R>>\nstartxref\n{x}\n%%EOF\n");
        let (good, bad) = (d.join("a.pdf"), d.join("b.pdf"));
        std::fs::write(&good, pdf).unwrap();
        std::fs::write(&bad, "not a pdf").unwrap();
        let (n, ratio) = super::info(&good.to_string_lossy()).unwrap();
        assert!(n == 1 && (ratio - 0.5).abs() < 0.01, "{n} {ratio}");
        assert!(super::page(&good.to_string_lossy(), 0, 300).unwrap().starts_with(b"\x89PNG"));
        assert!(super::info(&bad.to_string_lossy()).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
