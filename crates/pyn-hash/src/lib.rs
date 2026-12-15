//! Canonical hash encodings of revisions and audit events (docs/concepts/integrity.md). Frozen: a change to any byte
//! of an encoding needs a new domain tag, never an edit.

use sha2::{Digest, Sha256};

pub const REVISION_TAG: &str = "pyn-revision-v1";
pub const REVISION_V2_TAG: &str = "pyn-revision-v2";
pub const REVISION_V3_TAG: &str = "pyn-revision-v3";
pub const REVISION_V4_TAG: &str = "pyn-revision-v4";
pub const REVISION_V5_TAG: &str = "pyn-revision-v5";
/// The `hash_version` a revision stores for each revision encoding.
pub const REVISION_V1: u32 = 1;
pub const REVISION_V2: u32 = 2;
/// A revision that deletes its path: the v2 fields under its own tag.
pub const REVISION_V3: u32 = 3;
/// The v2 fields without the message, which the commit id covers.
pub const REVISION_V4: u32 = 4;
/// A revision that deletes its path: the v4 fields under their own tag.
pub const REVISION_V5: u32 = 5;
/// The `hash_version` an audit event stores for each audit encoding.
pub const AUDIT_V1: u32 = 1;
pub const AUDIT_V2: u32 = 2;
pub const AUDIT_V3: u32 = 3;
pub const AUDIT_TAG: &str = "pyn-audit-v1";
/// An event recorded by an administrator acting as `actor` in an access session: the v1 fields plus `acting_admin`.
pub const AUDIT_V2_TAG: &str = "pyn-audit-v2";
/// An event that names times: the v1 fields, the optional acting administrator, then the times sorted by name.
pub const AUDIT_V3_TAG: &str = "pyn-audit-v3";

/// The fields a revision hash covers. `previous` is the hash of the path's previous revision, `None` for the first.
#[derive(Debug, Clone, Copy)]
pub struct RevisionFields<'a> {
    pub path: &'a str,
    pub content: &'a str,
    pub previous: Option<&'a str>,
    pub author: &'a str,
    pub created_micros: i64,
    pub message: &'a str,
    pub restored_from: Option<u64>,
}

/// The fields a v2 revision hash covers. Object ids are given as an algorithm name and lowercase hex.
#[derive(Debug, Clone, Copy)]
pub struct RevisionV2Fields<'a> {
    pub path: &'a str,
    /// Git's octal file mode: `100644`, `100755` or `120000`.
    pub file_mode: &'a str,
    pub blob_algorithm: &'a str,
    pub blob_id: &'a str,
    pub previous: Option<&'a str>,
    pub user: &'a str,
    pub author_name: &'a str,
    pub author_email: &'a str,
    pub created_micros: i64,
    /// Minutes east of UTC.
    pub author_offset_minutes: i32,
    pub message: &'a str,
    pub restored_from: Option<u64>,
    pub commit_algorithm: &'a str,
    pub commit_id: &'a str,
}

/// The fields a v4 revision hash covers: those of v2 without the message, author identity and time, which the commit
/// id already covers.
#[derive(Debug, Clone, Copy)]
pub struct RevisionV4Fields<'a> {
    pub path: &'a str,
    pub file_mode: &'a str,
    pub blob_algorithm: &'a str,
    pub blob_id: &'a str,
    pub previous: Option<&'a str>,
    pub user: &'a str,
    pub restored_from: Option<u64>,
    pub commit_algorithm: &'a str,
    pub commit_id: &'a str,
}

/// The fields an audit event hash covers. `scope` is the log's storage key; `previous` is the preceding event's hash.
#[derive(Debug, Clone, Copy)]
pub struct AuditFields<'a> {
    pub scope: &'a str,
    pub previous: Option<&'a str>,
    pub created_micros: i64,
    pub actor: &'a str,
    pub action: &'a str,
    pub path: Option<&'a str>,
    pub detail: &'a str,
    /// The administrator acting as `actor`; `None` hashes under the v1 tag exactly as before the field existed.
    pub acting_admin: Option<&'a str>,
    /// Named times in microseconds, sorted by name; empty keeps the v1 or v2 encoding.
    pub times: &'a [(&'a str, i64)],
}

struct Encoder(Sha256);

impl Encoder {
    fn new(tag: &str) -> Self {
        let mut e = Self(Sha256::new());
        e.str(tag);
        e
    }

    fn str(&mut self, s: &str) {
        self.0.update((s.len() as u64).to_be_bytes());
        self.0.update(s.as_bytes());
    }

    fn opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(s) => {
                self.0.update([1]);
                self.str(s);
            }
            None => self.0.update([0]),
        }
    }

    fn opt_u64(&mut self, n: Option<u64>) {
        match n {
            Some(n) => {
                self.0.update([1]);
                self.0.update(n.to_be_bytes());
            }
            None => self.0.update([0]),
        }
    }

    fn i64(&mut self, n: i64) {
        self.0.update(n.to_be_bytes());
    }

    fn i32(&mut self, n: i32) {
        self.0.update(n.to_be_bytes());
    }

    fn finish(self) -> String {
        hex::encode(self.0.finalize())
    }
}

pub fn revision_hash(f: &RevisionFields<'_>) -> String {
    let mut e = Encoder::new(REVISION_TAG);
    e.str(f.path);
    e.str(f.content);
    e.opt_str(f.previous);
    e.str(f.author);
    e.i64(f.created_micros);
    e.str(f.message);
    e.opt_u64(f.restored_from);
    e.finish()
}

pub fn revision_hash_v2(f: &RevisionV2Fields<'_>) -> String {
    v2_fields(Encoder::new(REVISION_V2_TAG), f)
}

/// The hash of a revision that deletes its path; `file_mode` and `blob_id` are those of the removed content.
pub fn revision_hash_v3(f: &RevisionV2Fields<'_>) -> String {
    v2_fields(Encoder::new(REVISION_V3_TAG), f)
}

pub fn revision_hash_v4(f: &RevisionV4Fields<'_>) -> String {
    v4_fields(Encoder::new(REVISION_V4_TAG), f)
}

/// The hash of a revision that deletes its path; `file_mode` and `blob_id` are those of the removed content.
pub fn revision_hash_v5(f: &RevisionV4Fields<'_>) -> String {
    v4_fields(Encoder::new(REVISION_V5_TAG), f)
}

fn v4_fields(mut e: Encoder, f: &RevisionV4Fields<'_>) -> String {
    e.str(f.path);
    e.str(f.file_mode);
    e.str(f.blob_algorithm);
    e.str(f.blob_id);
    e.opt_str(f.previous);
    e.str(f.user);
    e.opt_u64(f.restored_from);
    e.str(f.commit_algorithm);
    e.str(f.commit_id);
    e.finish()
}

fn v2_fields(mut e: Encoder, f: &RevisionV2Fields<'_>) -> String {
    e.str(f.path);
    e.str(f.file_mode);
    e.str(f.blob_algorithm);
    e.str(f.blob_id);
    e.opt_str(f.previous);
    e.str(f.user);
    e.str(f.author_name);
    e.str(f.author_email);
    e.i64(f.created_micros);
    e.i32(f.author_offset_minutes);
    e.str(f.message);
    e.opt_u64(f.restored_from);
    e.str(f.commit_algorithm);
    e.str(f.commit_id);
    e.finish()
}

/// The v1 to v3 encoding the fields call for. Frozen: it also reads events stored without a version.
pub fn audit_version(f: &AuditFields<'_>) -> u32 {
    match (f.times.is_empty(), f.acting_admin) {
        (false, _) => AUDIT_V3,
        (true, Some(_)) => AUDIT_V2,
        (true, None) => AUDIT_V1,
    }
}

/// The hash by encoding `version`; `None` when the version is unknown or disagrees with the fields.
pub fn audit_hash(version: u32, f: &AuditFields<'_>) -> Option<String> {
    let tag = match (version, f.times.is_empty(), f.acting_admin) {
        (AUDIT_V1, true, None) => AUDIT_TAG,
        (AUDIT_V2, true, Some(_)) => AUDIT_V2_TAG,
        (AUDIT_V3, false, _) => AUDIT_V3_TAG,
        _ => return None,
    };
    let mut e = Encoder::new(tag);
    e.str(f.scope);
    e.opt_str(f.previous);
    e.i64(f.created_micros);
    e.str(f.actor);
    e.str(f.action);
    e.opt_str(f.path);
    e.str(f.detail);
    if f.times.is_empty() {
        if let Some(admin) = f.acting_admin {
            e.str(admin);
        }
        return Some(e.finish());
    }
    e.opt_str(f.acting_admin);
    e.0.update((f.times.len() as u64).to_be_bytes());
    for (name, micros) in f.times {
        e.str(name);
        e.i64(*micros);
    }
    Some(e.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hashed(f: &AuditFields<'_>) -> String {
        audit_hash(audit_version(f), f).unwrap()
    }

    fn first() -> RevisionFields<'static> {
        RevisionFields {
            path: "Content/a.umap",
            content: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            previous: None,
            author: "alice",
            created_micros: 1_700_000_000_123_456,
            message: "first",
            restored_from: None,
        }
    }

    #[test]
    fn revision_vectors_are_frozen() {
        let a = revision_hash(&first());
        assert_eq!(a, VECTOR_REVISION_1);
        let b = revision_hash(&RevisionFields {
            previous: Some(&a),
            message: "restore",
            restored_from: Some(1),
            ..first()
        });
        assert_eq!(b, VECTOR_REVISION_2);
    }

    const EMPTY_BLOB: &str = "473a0f4c3be8a93681a267e3b1e9a7dcda1185436fe141f7749120a303721813";

    fn first_v2() -> RevisionV2Fields<'static> {
        RevisionV2Fields {
            path: "Content/a.umap",
            file_mode: "100644",
            blob_algorithm: "sha256",
            blob_id: EMPTY_BLOB,
            previous: None,
            user: "alice",
            author_name: "Alice",
            author_email: "alice@example.com",
            created_micros: 1_700_000_000_123_456,
            author_offset_minutes: 0,
            message: "first",
            restored_from: None,
            commit_algorithm: "sha256",
            commit_id: "abababababababababababababababababababababababababababababababab",
        }
    }

    #[test]
    fn revision_v2_vectors_are_frozen() {
        let a = revision_hash_v2(&first_v2());
        assert_eq!(a, VECTOR_REVISION_V2_1);
        let b = revision_hash_v2(&RevisionV2Fields {
            file_mode: "100755",
            previous: Some(&a),
            author_name: "Alice Liddell",
            author_offset_minutes: -330,
            message: "restore",
            restored_from: Some(1),
            commit_id: "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
            ..first_v2()
        });
        assert_eq!(b, VECTOR_REVISION_V2_2);
    }

    #[test]
    fn a_deletion_hash_is_v2_fields_under_its_own_tag() {
        let v3 = revision_hash_v3(&first_v2());
        assert_eq!(v3, VECTOR_REVISION_V3_1);
        assert_ne!(v3, revision_hash_v2(&first_v2()));
    }

    fn first_v4() -> RevisionV4Fields<'static> {
        let v2 = first_v2();
        RevisionV4Fields {
            path: v2.path,
            file_mode: v2.file_mode,
            blob_algorithm: v2.blob_algorithm,
            blob_id: v2.blob_id,
            previous: None,
            user: v2.user,
            restored_from: None,
            commit_algorithm: v2.commit_algorithm,
            commit_id: v2.commit_id,
        }
    }

    #[test]
    fn revision_v4_and_v5_vectors_are_frozen() {
        let v4 = revision_hash_v4(&first_v4());
        let v5 = revision_hash_v5(&first_v4());
        assert_eq!(
            v4,
            "7c8a13a6af927d99e5da5ca532106e7418f7370e2cfc928b570e6b458c887ed0"
        );
        assert_eq!(
            v5,
            "bc2f556fd6630f4b244fa68c71869f743602f0732526ee7f283cf5e190f589cb"
        );
        assert_ne!(v4, v5);
        assert_ne!(v4, revision_hash_v2(&first_v2()));
    }

    #[test]
    fn every_v4_field_changes_the_hash() {
        let base = revision_hash_v4(&first_v4());
        let variants = [
            RevisionV4Fields {
                path: "b",
                ..first_v4()
            },
            RevisionV4Fields {
                file_mode: "120000",
                ..first_v4()
            },
            RevisionV4Fields {
                blob_algorithm: "sha1",
                ..first_v4()
            },
            RevisionV4Fields {
                blob_id: "x",
                ..first_v4()
            },
            RevisionV4Fields {
                previous: Some("p"),
                ..first_v4()
            },
            RevisionV4Fields {
                user: "bob",
                ..first_v4()
            },
            RevisionV4Fields {
                restored_from: Some(0),
                ..first_v4()
            },
            RevisionV4Fields {
                commit_algorithm: "sha1",
                ..first_v4()
            },
            RevisionV4Fields {
                commit_id: "x",
                ..first_v4()
            },
        ];
        for v in variants {
            assert_ne!(revision_hash_v4(&v), base);
        }
    }

    #[test]
    fn every_v2_field_changes_the_hash() {
        let base = revision_hash_v2(&first_v2());
        let variants = [
            RevisionV2Fields {
                path: "b",
                ..first_v2()
            },
            RevisionV2Fields {
                file_mode: "120000",
                ..first_v2()
            },
            RevisionV2Fields {
                blob_algorithm: "sha1",
                ..first_v2()
            },
            RevisionV2Fields {
                blob_id: "x",
                ..first_v2()
            },
            RevisionV2Fields {
                previous: Some("p"),
                ..first_v2()
            },
            RevisionV2Fields {
                user: "bob",
                ..first_v2()
            },
            RevisionV2Fields {
                author_name: "B",
                ..first_v2()
            },
            RevisionV2Fields {
                author_email: "b@example.com",
                ..first_v2()
            },
            RevisionV2Fields {
                created_micros: 1,
                ..first_v2()
            },
            RevisionV2Fields {
                author_offset_minutes: 60,
                ..first_v2()
            },
            RevisionV2Fields {
                message: "",
                ..first_v2()
            },
            RevisionV2Fields {
                restored_from: Some(0),
                ..first_v2()
            },
            RevisionV2Fields {
                commit_algorithm: "sha1",
                ..first_v2()
            },
            RevisionV2Fields {
                commit_id: "x",
                ..first_v2()
            },
        ];
        for v in variants {
            assert_ne!(revision_hash_v2(&v), base);
        }
    }

    #[test]
    fn v1_and_v2_never_collide_on_equal_fields() {
        assert_ne!(revision_hash(&first()), revision_hash_v2(&first_v2()));
    }

    #[test]
    fn an_audit_version_that_is_unknown_or_disagrees_with_the_fields_has_no_hash() {
        let plain = AuditFields {
            scope: "alice/game",
            previous: None,
            created_micros: 0,
            actor: "alice",
            action: "checkout",
            path: None,
            detail: "",
            acting_admin: None,
            times: &[],
        };
        let acted = AuditFields {
            acting_admin: Some("bob"),
            ..plain
        };
        let timed = AuditFields {
            times: &[("expires_at", 1)],
            ..acted
        };
        for (fields, own) in [(plain, AUDIT_V1), (acted, AUDIT_V2), (timed, AUDIT_V3)] {
            assert_eq!(audit_version(&fields), own);
            for version in [0, AUDIT_V1, AUDIT_V2, AUDIT_V3, 4] {
                assert_eq!(audit_hash(version, &fields).is_some(), version == own);
            }
        }
    }

    #[test]
    fn audit_vectors_are_frozen() {
        let a = hashed(&AuditFields {
            scope: "alice/game",
            previous: None,
            created_micros: 1_700_000_000_123_456,
            actor: "alice",
            action: "checkout",
            path: Some("Content/a.umap"),
            detail: "lease 8h",
            acting_admin: None,
            times: &[],
        });
        assert_eq!(a, VECTOR_AUDIT_1);
        let b = hashed(&AuditFields {
            scope: "alice/game",
            previous: Some(&a),
            created_micros: 1_700_000_001_000_000,
            actor: "bob",
            action: "repo_updated",
            path: None,
            detail: "",
            acting_admin: None,
            times: &[],
        });
        assert_eq!(b, VECTOR_AUDIT_2);
    }

    #[test]
    fn acting_admin_is_covered_and_never_collides_with_v1() {
        let plain = AuditFields {
            scope: "alice/game",
            previous: None,
            created_micros: 1_700_000_000_123_456,
            actor: "alice",
            action: "checkout",
            path: Some("Content/a.umap"),
            detail: "lease 8h",
            acting_admin: None,
            times: &[],
        };
        assert_eq!(hashed(&plain), VECTOR_AUDIT_1);
        let acted = hashed(&AuditFields {
            acting_admin: Some("bob"),
            ..plain
        });
        assert_ne!(acted, VECTOR_AUDIT_1);
        assert_ne!(
            acted,
            hashed(&AuditFields {
                acting_admin: Some("carol"),
                ..plain
            })
        );
        assert_ne!(
            hashed(&AuditFields {
                acting_admin: Some(""),
                ..plain
            }),
            VECTOR_AUDIT_1
        );
    }

    #[test]
    fn named_times_are_covered_and_leave_older_encodings_alone() {
        let plain = AuditFields {
            scope: "alice/game",
            previous: None,
            created_micros: 1_700_000_000_123_456,
            actor: "alice",
            action: "checkout",
            path: Some("Content/a.umap"),
            detail: "lease 8h",
            acting_admin: None,
            times: &[],
        };
        let timed = hashed(&AuditFields {
            times: &[("expires_at", 1_700_028_800_123_456)],
            ..plain
        });
        assert_eq!(timed, VECTOR_AUDIT_3);
        assert_ne!(timed, VECTOR_AUDIT_1);
        let variants = [
            AuditFields {
                times: &[("expires_at", 1_700_028_800_123_457)],
                ..plain
            },
            AuditFields {
                times: &[("ends_at", 1_700_028_800_123_456)],
                ..plain
            },
            AuditFields {
                times: &[("expires_at", 1_700_028_800_123_456), ("purge_at", 0)],
                ..plain
            },
            AuditFields {
                times: &[("expires_at", 1_700_028_800_123_456)],
                acting_admin: Some("bob"),
                ..plain
            },
        ];
        for v in variants {
            assert_ne!(hashed(&v), timed);
        }
        let acted = AuditFields {
            acting_admin: Some("bob"),
            ..plain
        };
        assert_ne!(
            hashed(&AuditFields {
                times: &[("expires_at", 0)],
                ..acted
            }),
            hashed(&acted)
        );
    }

    #[test]
    fn every_field_changes_the_hash() {
        let base = revision_hash(&first());
        let variants = [
            RevisionFields {
                path: "b",
                ..first()
            },
            RevisionFields {
                content: "x",
                ..first()
            },
            RevisionFields {
                previous: Some("p"),
                ..first()
            },
            RevisionFields {
                author: "bob",
                ..first()
            },
            RevisionFields {
                created_micros: 1,
                ..first()
            },
            RevisionFields {
                message: "",
                ..first()
            },
            RevisionFields {
                restored_from: Some(0),
                ..first()
            },
        ];
        for v in variants {
            assert_ne!(revision_hash(&v), base);
        }
    }

    #[test]
    fn field_boundaries_cannot_shift() {
        let a = revision_hash(&RevisionFields {
            path: "ab",
            content: "c",
            ..first()
        });
        let b = revision_hash(&RevisionFields {
            path: "a",
            content: "bc",
            ..first()
        });
        assert_ne!(a, b);
    }

    const VECTOR_REVISION_1: &str =
        "9c4caa53e94d5fa8fb261cb765f73725506641df99e225605e83f179ae0d9b52";
    const VECTOR_REVISION_2: &str =
        "858c075aa1d8e6e9d624aaf0c3cdc032c3e4a165a809ff4a38d6f49ba84e0790";
    const VECTOR_REVISION_V2_1: &str =
        "5b9cb79dd9a6deb197f72c532eb669b72d1e0820c6a8cb56bbc5d0fc838d52ed";
    const VECTOR_REVISION_V3_1: &str =
        "081218b2d39da72996468114f21b3281bc73fdaddba7118b06d189d7e8c4ad8d";
    const VECTOR_REVISION_V2_2: &str =
        "3d2323ad77d4713b6667982fe3f18a4613bdd068a56c023af00a61caa7e5bbe8";
    const VECTOR_AUDIT_1: &str = "4faf45d2108cab101ce1e890a016c314cfde33485307de1eace154d4e0edef8a";
    const VECTOR_AUDIT_2: &str = "ffb456bf011e957ddb3aafa9a4b301b822e22a3029cf8a52ee91c432ddfdc6d9";
    const VECTOR_AUDIT_3: &str = "301790ac764932125ec69f766e5469541bd5f9bc732b2ec1142e46e22b10dc7d";
}
