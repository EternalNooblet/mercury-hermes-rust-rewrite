use super::*;

fn item(kind: Kind, value: &str) -> Artifact {
    Artifact { id: value.into(), kind, value: value.into(), label: "x".into(), session_id: "s".into(), session_title: "Chat".into(), timestamp: 0.0, base_dir: PathBuf::new() }
}

#[test]
fn a_link_is_named_from_its_readable_slug_else_its_host_and_path() {
    assert_eq!(slug_title("https://example.com/guides/getting-started.html"), "Getting Started");
    // An identifier keeps its exact casing; a pure id segment is skipped for the one before it.
    assert_eq!(slug_title("https://github.com/org/repo/releases/tag/v1.0.1"), "v1.0.1");
    assert_eq!(slug_title("https://news.example.com/world/story-about-tides/12345"), "Story About Tides");
    assert_eq!(slug_title("https://www.example.com/a/"), "example.com/a");
    assert_eq!(slug_title("https://docs.example.com/caf%C3%A9_menu"), "Café Menu");
    assert_eq!(host_path_label("https://www.example.com/path/"), "example.com/path");
    assert_eq!(host_path_label("not a url"), "not a url");
}

#[test]
fn a_row_wears_its_extension_else_its_kind() {
    assert_eq!(type_tag(&item(Kind::File, "/tmp/report.md")), "md");
    assert_eq!(type_tag(&item(Kind::Image, "/tmp/photo.png?v=2")), "png");
    assert_eq!(type_tag(&item(Kind::Image, "data:image/webp;base64,AAAA")), "webp");
    assert_eq!(type_tag(&item(Kind::File, "/tmp/Makefile")), "file");
    assert_eq!(type_tag(&item(Kind::Link, "https://example.com/a.pdf")), "link");
}

#[test]
fn a_long_path_keeps_its_start_and_its_file_name_on_one_line() {
    assert_eq!(path_label("/tmp/a.md", 34), "/tmp/a.md");
    let long = path_label("/var/folders/xy/some/deeply/nested/output/folder/itinerary.md", 34);
    assert_eq!(long.chars().count(), 34);
    assert!(long.starts_with("/var/folder") && long.ends_with("folder/itinerary.md") && long.contains('…'), "{long}");
}

#[test]
fn a_files_type_comes_from_its_name_on_every_platform() {
    for (value, want) in [
        (r"\\?\C:\Users\a\trip-output\itinerary.md", Some("md")),
        (r"C:\trip\budget.csv", Some("csv")),
        ("/home/a/trip/rail-pass.pdf", Some("pdf")),
        ("https://example.com/maps/kyoto.png?size=2#top", Some("png")),
        ("https://example.com/v1.2/download", None),
        (r"\\?\C:\trip.d\README", None),
    ] {
        assert_eq!(extension(value), want, "{value}");
    }
}
