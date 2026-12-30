/// The block of a store in this machine's temporary folder: 4096, or more on
/// a drive that asks for it. A page write takes whole blocks.
fn block_here() -> usize {
    static BLOCK: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BLOCK.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(".store-io-block-{}", std::process::id()));
        let opts = store_io::StoreOptions::default()
            .with_trust(store_io::Trust::default().with_override_refusal(true));
        let store = store_io::Store::create(&dir, opts).unwrap();
        let block = store.report().block_size as usize;
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
        block
    })
}
