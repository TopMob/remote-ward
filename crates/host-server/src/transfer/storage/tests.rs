use super::*;

fn copy(source: PathBuf, destination: &Path) -> io::Result<()> {
    let mut tx = Source::new(source, || true)?;
    let mut rx = Sink::new(destination, tx.offer.clone())?;
    while !rx.write(tx.read()?, &|| true)? {}
    Ok(())
}

#[test]
fn empty_and_nested_unicode_tree() -> io::Result<()> {
    let src = tempfile::tempdir()?;
    let dst = tempfile::tempdir()?;
    let root = src.path().join("Набор");
    fs::create_dir_all(root.join("零/empty"))?;
    fs::write(root.join("ноль"), [])?;
    for i in 0..250 {
        fs::write(root.join(format!("零/{i}")), i.to_string())?;
    }
    copy(root, dst.path())?;
    let result = dst.path().join("Набор");
    assert!(result.join("零/empty").is_dir());
    assert_eq!(fs::read(result.join("ноль"))?.len(), 0);
    for i in 0..250 {
        assert_eq!(
            fs::read_to_string(result.join(format!("零/{i}")))?,
            i.to_string()
        );
    }
    Ok(())
}

#[test]
fn entry_limits_and_receiver_paths_are_checked_before_writes() -> io::Result<()> {
    let dst = tempfile::tempdir()?;
    let offer = Offer {
        name: "safe".into(),
        directory: true,
        bytes: 0,
        entries: 2,
    };
    for (entries, bytes) in [(0, 0), (MAX_ENTRIES + 1, 0), (1, MAX_BYTES + 1)] {
        assert!(Sink::new(
            dst.path(),
            Offer {
                entries,
                bytes,
                ..offer.clone()
            }
        )
        .is_err());
    }
    for path in ["../outside", "C:/outside", "a/b", "a:stream", "CON"] {
        let mut rx = Sink::new(dst.path(), offer.clone())?;
        rx.write(
            Block::Entry {
                path: String::new(),
                size: None,
            },
            &|| true,
        )?;
        assert!(rx
            .write(
                Block::Entry {
                    path: path.into(),
                    size: Some(0)
                },
                &|| true
            )
            .is_err());
    }
    assert_eq!(fs::read_dir(dst.path())?.count(), 0);
    Ok(())
}

#[test]
fn reject_paths_links_low_space_and_collisions() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    for path in [
        "../escape",
        "a//b",
        "a/..",
        "/abs",
        "C:/file",
        "a:b",
        "CON.txt",
        "nul",
        "x.",
        "a\\b",
        "a/./b",
        "a/ ",
    ] {
        assert!(relative(path).is_err(), "{path}");
    }
    assert!(relative(&format!("{}f", "x/".repeat(32))).is_err());
    let file = root.join("single");
    fs::write(&file, b"abc")?;
    let mut tx = Source::new(file.clone(), || true)?;
    assert!(
        matches!(Sink::new(root,tx.offer.clone()),Err(e) if e.kind()==io::ErrorKind::AlreadyExists)
    );
    assert!(
        matches!(Sink::prepare(root,tx.offer.clone(),vec![],1),Err(e) if e.kind()==io::ErrorKind::StorageFull)
    );
    let dst = tempfile::tempdir()?;
    {
        let mut rx = Sink::new(dst.path(), tx.offer.clone())?;
        rx.write(tx.read()?, &|| true)?;
        rx.write(tx.read()?, &|| true)?;
        fs::write(dst.path().join("single"), b"keep")?;
        assert!(rx.write(tx.read()?, &|| true).is_err());
    }
    assert_eq!(fs::read(dst.path().join("single"))?, b"keep");
    assert_eq!(fs::read_dir(dst.path())?.count(), 1);
    fs::hard_link(&file, root.join("other"))?;
    assert!(Source::new(file, || true).is_err());
    Ok(())
}

#[test]
fn incomplete_corrupt_or_cancelled_never_publishes() -> io::Result<()> {
    let src = tempfile::tempdir()?;
    let dst = tempfile::tempdir()?;
    let file = src.path().join("test");
    fs::write(&file, vec![8; 2000])?;
    for mode in 0..3 {
        {
            let mut tx = Source::new(file.clone(), || true)?;
            let mut rx = Sink::new(dst.path(), tx.offer.clone())?;
            rx.write(tx.read()?, &|| true)?;
            rx.write(tx.read()?, &|| true)?;
            if mode != 0 {
                rx.write(tx.read()?, &|| true)?;
                let end = if mode == 1 {
                    Block::End([0; 32])
                } else {
                    tx.read()?
                };
                assert!(rx.write(end, &|| mode != 2).is_err());
            }
        }
        assert_eq!(fs::read_dir(dst.path())?.count(), 0);
    }
    Ok(())
}

#[test]
#[ignore = "writes and verifies a temporary file larger than 4 GiB"]
fn large_file() -> io::Result<()> {
    let src = tempfile::tempdir()?;
    let dst = tempfile::tempdir()?;
    let file = src.path().join("large");
    let len = (1u64 << 32) + 123;
    File::create(&file)?.set_len(len)?;
    copy(file, dst.path())?;
    let out = dst.path().join("large");
    assert_eq!(fs::metadata(&out)?.len(), len);
    let mut reader = BufReader::new(File::open(out)?);
    let mut buffer = vec![0; 65536];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        assert!(buffer[..n].iter().all(|&b| b == 0));
    }
    Ok(())
}
