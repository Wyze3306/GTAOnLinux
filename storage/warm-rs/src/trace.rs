use std::{
    io::{self, BufRead},
    path::{Component, Path},
};

pub const BLOCK: u64 = 1 << 20;
const MAX_LINE: usize = 64 * 1024;

// The mount emits one row per 1 MiB block touched. The actual read can span several.
#[derive(serde::Deserialize)]
pub struct Read {
    _timestamp: u64,
    pub tid: u32,
    pub name: String,
    pub block: u64,
    pub offset: u64,
    length: u64,
}

#[derive(Default)]
pub struct Rows {
    pending: Vec<u8>,
    oversize: bool,
}

impl Rows {
    fn finish_line(&mut self, consume: &mut impl FnMut(Read)) {
        if !self.oversize
            && self.pending.first() == Some(&b'[')
            && let Ok(row) = serde_json::from_slice::<Read>(&self.pending)
        {
            let (block, off, len) = (row.block, row.offset, row.length);
            let path = Path::new(&row.name);
            let safe = !row.name.is_empty()
                && !row.name.contains('\0')
                && path.components().all(|p| matches!(p, Component::Normal(_)));
            if safe
                && len != 0
                && block.is_multiple_of(BLOCK)
                && block / BLOCK >= off / BLOCK
                && block <= off.saturating_add(len - 1)
            {
                consume(row);
            }
        }
        self.pending.clear();
        self.oversize = false;
    }

    /// Keep a partial write across EOF when following a growing trace.
    pub fn drain(
        &mut self,
        input: &mut impl BufRead,
        final_line: bool,
        mut consume: impl FnMut(Read),
    ) -> io::Result<u64> {
        let mut read = 0;
        loop {
            let bytes = input.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            let end = bytes.iter().position(|&b| b == b'\n');
            let part = &bytes[..end.unwrap_or(bytes.len())];
            if self.pending.len() + part.len() > MAX_LINE {
                self.oversize = true;
            }
            if !self.oversize {
                self.pending.extend_from_slice(part);
            }
            let count = part.len() + usize::from(end.is_some());
            if end.is_some() {
                self.finish_line(&mut consume);
            }
            input.consume(count);
            read += count as u64;
        }
        if final_line {
            self.finish_line(&mut consume);
        }
        Ok(read)
    }
}
