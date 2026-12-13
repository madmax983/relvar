use super::*;

#[test]
fn mem_provider_clones_share_devices() {
    let mut provider = MemProvider::new();
    let mut device = provider.open_device("a").unwrap();
    device.write_page(0, &[7u8; PAGE_SIZE]).unwrap();

    let mut reopened = provider.clone().open_device("a").unwrap();
    let mut page = [0u8; PAGE_SIZE];
    reopened.read_page(0, &mut page).unwrap();
    assert_eq!(page, [7u8; PAGE_SIZE]);
}

#[test]
fn mem_provider_create_replaces_and_remove_forgets() {
    let mut provider = MemProvider::new();
    provider
        .open_device("a")
        .unwrap()
        .write_page(0, &[1u8; PAGE_SIZE])
        .unwrap();
    assert!(provider.device_exists("a"));
    assert_eq!(provider.create_device("a").unwrap().page_count(), 0);

    provider.remove_device("a").unwrap();
    assert!(!provider.device_exists("a"));
    provider.remove_device("a").unwrap();
}

#[test]
fn heap_device_names_follow_the_relvar() {
    assert_eq!(heap_device("EMP"), "EMP.heap");
    assert_eq!(heap_journal_device("EMP.heap"), "EMP.heap.journal");
}

#[cfg(feature = "std")]
mod directory {
    use super::*;

    #[test]
    fn directory_provider_maps_names_to_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = DirectoryProvider::open(dir.path().join("db")).unwrap();
        assert!(!provider.device_exists("x.heap"));
        provider
            .create_device("x.heap")
            .unwrap()
            .write_page(0, &[3u8; PAGE_SIZE])
            .unwrap();
        assert!(dir.path().join("db").join("x.heap").exists());
        assert_eq!(provider.open_device("x.heap").unwrap().page_count(), 1);
        provider.remove_device("x.heap").unwrap();
        provider.remove_device("x.heap").unwrap();
        assert!(!provider.device_exists("x.heap"));
    }

    #[test]
    fn directory_provider_locks_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let _first = DirectoryProvider::open(dir.path()).unwrap();
        assert!(DirectoryProvider::open(dir.path()).is_err());
    }
}
