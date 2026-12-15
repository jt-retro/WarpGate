use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const CHUNK_SIZE: usize = 256 * 1024;
const ZIP64_LIMIT: u64 = 0xFFFF_FFFF;

fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut c = i;
        for _ in 0..8 {
            if c & 1 != 0 {
                c = 0xEDB8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
        }
        table[i as usize] = c;
        i += 1;
    }
    table
}

fn crc32_update(table: &[u32; 256], mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

struct ZipEntryMeta {
    name_bytes: Vec<u8>,
    crc32: u32,
    size: u64,
    local_offset: u64,
}

fn collect_files_recursive(
    root: &Path,
    cur: &Path,
    out: &mut Vec<(PathBuf, String, u64)>,
) -> io::Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_files_recursive(root, &path, out)?;
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push((path, rel, size));
        }
    }
    Ok(())
}

/// Streams an explicit list of `(path, archive_entry_name)` into a Store-mode ZIP/ZIP64.
pub fn pack_files_to_zip(files: &[(PathBuf, String)], dest_zip: &Path) -> Result<u64, String> {
    let list: Vec<(PathBuf, String, u64)> = files
        .iter()
        .filter(|(p, _)| p.is_file())
        .map(|(p, name)| {
            let sz = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            (p.clone(), name.clone(), sz)
        })
        .collect();
    pack_entries_to_zip(list, dest_zip, |_, _| {})
}

/// Streams a folder into a standard Store-mode ZIP (with automatic ZIP64 support for >4GB)
/// using <512 KB RAM at full disk speed.
pub fn pack_folder_to_zip<F>(
    folder: &Path,
    dest_zip: &Path,
    on_progress: F,
) -> Result<u64, String>
where
    F: FnMut(u64, u64),
{
    let mut files = Vec::new();
    collect_files_recursive(folder, folder, &mut files)
        .map_err(|e| format!("Failed reading folder: {e}"))?;
    pack_entries_to_zip(files, dest_zip, on_progress)
}

fn pack_entries_to_zip<F>(
    files: Vec<(PathBuf, String, u64)>,
    dest_zip: &Path,
    mut on_progress: F,
) -> Result<u64, String>
where
    F: FnMut(u64, u64),
{
    if files.is_empty() {
        return Err("No files to pack".to_string());
    }

    let total_bytes: u64 = files.iter().map(|(_, _, sz)| *sz).sum();
    let table = crc32_table();

    let out_file = File::create(dest_zip).map_err(|e| format!("Failed creating zip: {e}"))?;
    let mut w = BufWriter::with_capacity(CHUNK_SIZE, out_file);
    let mut entries: Vec<ZipEntryMeta> = Vec::with_capacity(files.len());
    let mut offset: u64 = 0;
    let mut done_bytes: u64 = 0;
    let mut buf = vec![0u8; CHUNK_SIZE];

    on_progress(0, total_bytes.max(1));

    for (src_path, rel_name, file_size) in files {
        let name_bytes = rel_name.into_bytes();
        let local_offset = offset;
        let use_zip64 = file_size >= ZIP64_LIMIT;

        let mut extra = Vec::new();
        if use_zip64 {
            extra.extend_from_slice(&0x0001u16.to_le_bytes()); // ZIP64 tag
            extra.extend_from_slice(&16u16.to_le_bytes());
            extra.extend_from_slice(&file_size.to_le_bytes());
            extra.extend_from_slice(&file_size.to_le_bytes());
        }

        let ver_needed: u16 = if use_zip64 { 45 } else { 20 };
        let flags: u16 = 0x0800; // UTF-8 filename flag
        let size32 = if use_zip64 { 0xFFFF_FFFFu32 } else { file_size as u32 };

        // Write Local File Header (CRC32 patched after streaming file bytes)
        let mut hdr = Vec::with_capacity(30 + name_bytes.len() + extra.len());
        hdr.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        hdr.extend_from_slice(&ver_needed.to_le_bytes());
        hdr.extend_from_slice(&flags.to_le_bytes());
        hdr.extend_from_slice(&0u16.to_le_bytes()); // Store (no compression)
        hdr.extend_from_slice(&0u16.to_le_bytes()); // mod time
        hdr.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date
        hdr.extend_from_slice(&0u32.to_le_bytes()); // crc32 placeholder (offset +14)
        hdr.extend_from_slice(&size32.to_le_bytes());
        hdr.extend_from_slice(&size32.to_le_bytes());
        hdr.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        hdr.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        hdr.extend_from_slice(&name_bytes);
        hdr.extend_from_slice(&extra);

        w.write_all(&hdr).map_err(|e| e.to_string())?;
        offset += hdr.len() as u64;

        let mut src = File::open(&src_path).map_err(|e| format!("Failed opening file: {e}"))?;
        let mut crc = 0u32;
        let mut actual_size = 0u64;
        loop {
            let n = src.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            crc = crc32_update(&table, crc, &buf[..n]);
            w.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            actual_size += n as u64;
            offset += n as u64;
            done_bytes += n as u64;
            on_progress(done_bytes, total_bytes.max(1));
        }

        // Patch CRC32 in Local File Header
        w.flush().map_err(|e| e.to_string())?;
        let inner = w.get_mut();
        inner
            .seek(SeekFrom::Start(local_offset + 14))
            .map_err(|e| e.to_string())?;
        inner
            .write_all(&crc.to_le_bytes())
            .map_err(|e| e.to_string())?;
        inner
            .seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;

        entries.push(ZipEntryMeta {
            name_bytes,
            crc32: crc,
            size: actual_size,
            local_offset,
        });
    }

    let cd_offset = offset;
    let mut cd_size: u64 = 0;

    for e in &entries {
        let need_size64 = e.size >= ZIP64_LIMIT;
        let need_off64 = e.local_offset >= ZIP64_LIMIT;
        let mut extra = Vec::new();
        if need_size64 || need_off64 {
            let mut body = Vec::new();
            if need_size64 {
                body.extend_from_slice(&e.size.to_le_bytes());
                body.extend_from_slice(&e.size.to_le_bytes());
            }
            if need_off64 {
                body.extend_from_slice(&e.local_offset.to_le_bytes());
            }
            extra.extend_from_slice(&0x0001u16.to_le_bytes());
            extra.extend_from_slice(&(body.len() as u16).to_le_bytes());
            extra.extend_from_slice(&body);
        }

        let ver: u16 = if !extra.is_empty() { 45 } else { 20 };
        let size32 = if need_size64 { 0xFFFF_FFFFu32 } else { e.size as u32 };
        let off32 = if need_off64 { 0xFFFF_FFFFu32 } else { e.local_offset as u32 };

        let mut cd = Vec::with_capacity(46 + e.name_bytes.len() + extra.len());
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&ver.to_le_bytes());
        cd.extend_from_slice(&ver.to_le_bytes());
        cd.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8
        cd.extend_from_slice(&0u16.to_le_bytes()); // Store
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0x0021u16.to_le_bytes());
        cd.extend_from_slice(&e.crc32.to_le_bytes());
        cd.extend_from_slice(&size32.to_le_bytes());
        cd.extend_from_slice(&size32.to_le_bytes());
        cd.extend_from_slice(&(e.name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
        cd.extend_from_slice(&0u16.to_le_bytes()); // int attr
        cd.extend_from_slice(&0u32.to_le_bytes()); // ext attr
        cd.extend_from_slice(&off32.to_le_bytes());
        cd.extend_from_slice(&e.name_bytes);
        cd.extend_from_slice(&extra);

        w.write_all(&cd).map_err(|err| err.to_string())?;
        cd_size += cd.len() as u64;
        offset += cd.len() as u64;
    }

    let count64 = entries.len() as u64;
    let need_eocd64 = count64 >= 0xFFFF || cd_size >= ZIP64_LIMIT || cd_offset >= ZIP64_LIMIT;
    if need_eocd64 {
        let eocd64_offset = offset;
        let mut z64 = Vec::with_capacity(56);
        z64.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        z64.extend_from_slice(&44u64.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&45u16.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&0u32.to_le_bytes());
        z64.extend_from_slice(&count64.to_le_bytes());
        z64.extend_from_slice(&count64.to_le_bytes());
        z64.extend_from_slice(&cd_size.to_le_bytes());
        z64.extend_from_slice(&cd_offset.to_le_bytes());
        w.write_all(&z64).map_err(|e| e.to_string())?;
        offset += z64.len() as u64;

        let mut loc = Vec::with_capacity(20);
        loc.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        loc.extend_from_slice(&0u32.to_le_bytes());
        loc.extend_from_slice(&eocd64_offset.to_le_bytes());
        loc.extend_from_slice(&1u32.to_le_bytes());
        w.write_all(&loc).map_err(|e| e.to_string())?;
        offset += loc.len() as u64;
    }

    let count16 = if count64 >= 0xFFFF { 0xFFFFu16 } else { count64 as u16 };
    let cd_size32 = if cd_size >= ZIP64_LIMIT { 0xFFFF_FFFFu32 } else { cd_size as u32 };
    let cd_off32 = if cd_offset >= ZIP64_LIMIT { 0xFFFF_FFFFu32 } else { cd_offset as u32 };

    let mut eocd = Vec::with_capacity(22);
    eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&count16.to_le_bytes());
    eocd.extend_from_slice(&count16.to_le_bytes());
    eocd.extend_from_slice(&cd_size32.to_le_bytes());
    eocd.extend_from_slice(&cd_off32.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    w.write_all(&eocd).map_err(|e| e.to_string())?;
    offset += eocd.len() as u64;

    w.flush().map_err(|e| e.to_string())?;
    Ok(offset)
}

pub fn copy_file_with_progress<F>(src: &Path, dest: &Path, mut on_progress: F) -> Result<u64, String>
where
    F: FnMut(u64, u64),
{
    let total = fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    let mut r = File::open(src).map_err(|e| format!("Failed opening file: {e}"))?;
    let mut w = BufWriter::with_capacity(CHUNK_SIZE, File::create(dest).map_err(|e| e.to_string())?);
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut done = 0u64;
    on_progress(0, total.max(1));
    loop {
        let n = r.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        on_progress(done, total.max(1));
    }
    w.flush().map_err(|e| e.to_string())?;
    Ok(done)
}
