use vault_fixture::{errors::ImportError, manifest::decode_manifest};

#[test]
fn aliases_conflict_at_the_import_boundary() {
    for text in [
        "pkg/file=4\npkg/file=4",
        "pkg/file=4\n./pkg//file=9",
        "pkg/./file=9\n# valid comment\npkg/file=4",
    ] {
        let err = decode_manifest(text).unwrap_err();
        assert_eq!(err, ImportError::DuplicateMember("pkg/file".to_owned()));
        assert_eq!(err.to_string(), "duplicate archive member: pkg/file");
    }
}

#[test]
fn canonical_unique_members_and_existing_validation_are_unchanged() {
    let manifest = decode_manifest("./a//b = 8\na/c = 9").unwrap();
    assert_eq!(manifest.members.len(), 2);
    assert_eq!(manifest.members["a/b"], 8);
    assert_eq!(manifest.members["a/c"], 9);
    assert_eq!(decode_manifest("abc\n").unwrap_err(), ImportError::InvalidLine(1));
    assert_eq!(decode_manifest("../x=3").unwrap_err(), ImportError::InvalidMember("../x".to_owned()));
    assert_eq!(decode_manifest("x=oops").unwrap_err(), ImportError::InvalidLine(1));
}
