/// Whether both stores are whole and hold the same regions with the same
/// bytes.
fn same_contents(a: &Store, b: &Store) -> Result<bool, Error> {
    // Both stores' bytes, 1 MiB at a time: `read` fills one piece of each.
    fn same_bytes(
        len: u64,
        read: impl Fn(u64, &mut [u8], &mut [u8]) -> Result<bool, Error>,
    ) -> Result<bool, Error> {
        let (mut x, mut y) = (vec![0; 1 << 20], vec![0; 1 << 20]);
        let mut at = 0;
        while at < len {
            let n = (len - at).min(1 << 20) as usize;
            if !read(at, &mut x[..n], &mut y[..n])? || x[..n] != y[..n] {
                return Ok(false);
            }
            at += n as u64;
        }
        Ok(true)
    }
    // Two shadow regions' versions in use, page by page.
    fn same_pages(
        pages: u32,
        size: usize,
        x: &ShadowSnapshot,
        y: &ShadowSnapshot,
    ) -> Result<bool, Error> {
        let (mut p, mut q) = (vec![0; size], vec![0; size]);
        for page in 0..pages {
            x.read(page, &mut p)?;
            y.read(page, &mut q)?;
            if p != q {
                return Ok(false);
            }
        }
        Ok(x.root() == y.root() && x.log_position() == y.log_position())
    }
    let regions = |s: &Store| {
        let r = s.regions().into_iter().map(|r| (r.name, r.kind));
        let mut r: Vec<(String, RegionKind)> = r.collect();
        r.sort_by(|x, y| x.0.cmp(&y.0));
        r
    };
    // Closed cleanly (format 1 does not say), and nothing damaged, lost or
    // given up. The list above leaves out only what the open could not use:
    // each check counts.
    let whole = |s: &Store| {
        let table = &s.report().metadata;
        (table.clean_close || s.report().format == 1)
            && !s.frozen()
            && s.unavailable_regions().is_empty()
            && table.invalid_entries.is_empty()
            && table.lost_header_writes.is_empty()
            && table.superseded.is_empty()
            && table.shadow_rollbacks.is_empty()
    };
    if !whole(a) || !whole(b) || regions(a) != regions(b) {
        return Ok(false);
    }
    for (name, kind) in regions(a) {
        let same = match kind {
            RegionKind::Append => {
                let (x, y) = (a.append_region(&name)?, b.append_region(&name)?);
                x.generation() == y.generation()
                    && x.size() == y.size()
                    && same_bytes(x.size(), |at, p, q| Ok(x.read(at, p)? == y.read(at, q)?))?
            }
            RegionKind::Page => {
                let (x, y) = (a.page_region(&name)?, b.page_region(&name)?);
                x.generation() == y.generation()
                    && x.size() == y.size()
                    && same_bytes(x.size(), |at, p, q| {
                        Ok(x.read(x.pos(at)?, p)? == y.read(y.pos(at)?, q)?)
                    })?
            }
            RegionKind::Slot => a.slot(&name)?.read() == b.slot(&name)?.read(),
            RegionKind::Shadow => {
                let (x, y) = (a.shadow_region(&name)?, b.shadow_region(&name)?);
                x.generation() == y.generation()
                    && x.pages() == y.pages()
                    && x.page_size() == y.page_size()
                    && same_pages(x.pages(), x.page_size(), &x.snapshot()?, &y.snapshot()?)?
            }
            // A kind added since: not compared, so not the same.
            _ => false,
        };
        if !same {
            return Ok(false);
        }
    }
    Ok(true)
}
