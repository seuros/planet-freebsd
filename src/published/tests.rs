use super::*;

#[tokio::test]
async fn compare_public_feeds_without_a_network() {
    let empty = r#"<feed xmlns="http://www.w3.org/2005/Atom"><id>https://planet.example/</id><title>Planet</title><updated>2026-09-07T12:00:00Z</updated></feed>"#;
    let entry = "<entry><id>https://planet.example/post</id><title>Old post</title><updated>2026-09-07T12:00:00Z</updated><published>2026-09-07T12:00:00Z</published></entry>";
    let full = empty.replace("</feed>", &format!("{entry}</feed>"));
    assert!(!atom_changed(empty.into(), empty.replace("09-07", "11-26"), false).await.unwrap());
    // A rebuilt continuous release: only the entry's revision time moves.
    let rebuilt = full.replace(
        "<updated>2026-09-07T12:00:00Z</updated><published>",
        "<updated>2026-11-29T03:40:00Z</updated><published>",
    );
    assert_ne!(rebuilt, full);
    assert!(!atom_changed(full.clone(), rebuilt.clone(), true).await.unwrap());
    assert!(
        atom_changed(full.clone(), rebuilt.replace("Old post", "Build 204"), true).await.unwrap()
    );
    for (old, new) in
        [(empty, full.clone()), (&full, empty.into()), (&full, full.replace("Old post", "Edited"))]
    {
        assert!(atom_changed(old.into(), new, true).await.unwrap());
    }
    assert!(
        atom_changed(full.clone(), full.replace(".example/", ".invalid/"), false).await.is_err()
    );
    assert!(atom_changed("<html/>".into(), full, false).await.is_err());

    let opml = "<opml><body/></opml>";
    let added = r#"<opml><body><outline text="New source" xmlUrl="https://planet.example/rss"/></body></opml>"#;
    assert!(!opml_changed(added, added).unwrap());
    assert!(opml_changed(opml, added).unwrap());
    assert!(opml_changed("<html/>", added).is_err());
}
