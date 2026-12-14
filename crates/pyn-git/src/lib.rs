//! A reader and writer for git's on-disk formats, implemented in house: loose objects, packs (offset and
//! reference deltas, pack index v2), refs and `packed-refs`, config (read and edit), refspecs, remotes, the index
//! (v2 to v4), `.git` files and `init` of an empty repository.
//! Packs are read, ingested (`index_pack`, thin packs included) and written, and `reachable_objects` walks what a fetch needs, `bundle` reads and writes git bundle headers, and the `shallow` file marks commits whose parents are absent.
//! No git library or binary is involved. Depends only on `pyn-object` for ids and object encodings.

mod bundle;
mod canonical;
mod config;
mod config_file;
pub mod counters;
mod delta;
mod error;
mod filter;
mod index;
mod ingest;
mod init;
mod odb;
mod pack;
mod pack_refs;
mod pack_write;
mod quote;
mod reflog;
mod refs;
mod refspec;
mod remote;
mod repo;
mod shallow;
mod storage;
mod util;
mod walk;

pub use bundle::{Bundle, Prerequisite, write_header as write_bundle_header};
pub use canonical::canonicalize;
pub use config::{Config, Entry as ConfigEntry, Identity};
pub use config_file::{ConfigFile, LockedConfig, quote_value};
pub use delta::create as create_delta;
pub use error::{Error, Result};
pub use filter::ObjectFilter;
pub use index::{Index, IndexEntry, Timestamp, stat_word};
pub use ingest::{IngestLimits, IngestedPack, MAX_DELTA_DEPTH, index_pack};
pub use init::init;
pub use odb::{Object, ObjectDb, PromisorFetch, set_promisor_fetch};
pub use pack::{EntryKind, Pack};
pub use pack_write::{PackEntry, PackIndexEntry, PackSummary, PackWriter, write_pack};
pub use quote::sq_quote;
pub use reflog::{Appended, ReflogEntry, logged_by_default};
pub use refs::{
    Expect, Kept, PackedRef, Ref, RefObserver, RefStore, RefUpdate, TxState,
    check_name as check_ref_name,
};
pub use refspec::{Refspec, map_ref};
pub use remote::{
    Remote, Tracking, add_remote, branches_tracking, is_valid_remote_name, promisor_remotes,
    remote_names, remove_remote, rename_remote, set_tracking, tracking, unset_tracking,
};
pub use repo::{Repository, resolve_git_dir};
pub use shallow::{read_shallow, write_shallow};
pub use storage::{Garbage, LooseObject, PackItem, PackOptions, name_hash};
pub use walk::{
    Deepen, INFINITE_DEPTH, Reachable, ShallowCut, commits_newest_first, existing, peel,
    reachable_objects, reachable_objects_filtered, real_parents, shallow_cut,
};
