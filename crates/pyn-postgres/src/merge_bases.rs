//! Lowest common ancestors by a newest-first walk. A commit is numbered after its parents, so a commit's flags are
//! final when it is taken, and the walk ends once only ancestors of found bases are waiting.

use std::collections::{BinaryHeap, HashMap};

use pyn_core::{ObjectId, RepoId, Result};
use sqlx::{PgPool, Row};

use crate::num::row_limit;
use crate::{db, object_id};

/// Commits read below the ones asked for, doubling with each read.
const FIRST_WINDOW: usize = 64;
const LAST_WINDOW: usize = 4096;

const FROM_A: u8 = 1;
const FROM_B: u8 = 2;
/// An ancestor of a common ancestor.
const STALE: u8 = 4;

struct Commits<'a> {
    pool: &'a PgPool,
    repo: &'a RepoId,
    window: usize,
    read: HashMap<ObjectId, (i64, Vec<ObjectId>)>,
}

impl Commits<'_> {
    async fn load(&mut self, ids: &[ObjectId]) -> Result<()> {
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !self.read.contains_key(id))
            .map(ObjectId::to_hex)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let rows = sqlx::query(
            "WITH named(seq) AS (SELECT seq FROM commits WHERE repo = $1 AND id = ANY($2)),
             wanted(seq) AS (
                 SELECT seq FROM named
                 UNION (SELECT seq FROM commits WHERE repo = $1 AND seq < (SELECT max(seq) FROM named)
                        ORDER BY seq DESC LIMIT $3)
             )
             SELECT seq, id, parents FROM commits WHERE repo = $1 AND seq = ANY(ARRAY(SELECT seq FROM wanted))",
        )
        .bind(self.repo.as_str())
        .bind(missing)
        .bind(row_limit(self.window))
        .fetch_all(self.pool)
        .await
        .map_err(db)?;
        self.window = (self.window * 2).min(LAST_WINDOW);
        for row in rows {
            let parents = row
                .get::<Vec<String>, _>("parents")
                .iter()
                .map(|p| object_id(p, "commit parent"))
                .collect::<Result<_>>()?;
            let id = object_id(&row.get::<String, _>("id"), "commit id")?;
            self.read.insert(id, (row.get("seq"), parents));
        }
        Ok(())
    }
}

/// The common ancestors of `a` and `b` that are no ancestor of another, ordered by id.
pub(crate) async fn merge_bases(
    pool: &PgPool,
    repo: &RepoId,
    a: &ObjectId,
    b: &ObjectId,
) -> Result<Vec<ObjectId>> {
    if a == b {
        return Ok(vec![*a]);
    }
    let mut commits = Commits {
        pool,
        repo,
        window: FIRST_WINDOW,
        read: HashMap::new(),
    };
    commits.load(&[*a, *b]).await?;
    let mut flags: HashMap<ObjectId, u8> = HashMap::new();
    // Waiting commits by number, which is unique in a repository.
    let mut queue = BinaryHeap::new();
    let mut waiting = HashMap::new();
    for (id, side) in [(a, FROM_A), (b, FROM_B)] {
        let Some((seq, _)) = commits.read.get(id) else {
            return Ok(Vec::new());
        };
        flags.insert(*id, side);
        queue.push(*seq);
        waiting.insert(*seq, *id);
    }
    let mut bases = Vec::new();
    // Entries of the queue that are not stale.
    let mut live = queue.len();
    while live > 0 {
        let Some(id) = queue.pop().and_then(|seq| waiting.remove(&seq)) else {
            break;
        };
        let mut mine = flags.get(&id).copied().unwrap_or_default();
        if mine & STALE == 0 {
            live -= 1;
            if mine == FROM_A | FROM_B {
                bases.push(id);
                mine |= STALE;
            }
        }
        let parents = commits
            .read
            .get(&id)
            .map_or_else(Vec::new, |(_, parents)| parents.clone());
        commits.load(&parents).await?;
        for parent in parents {
            let Some((seq, _)) = commits.read.get(&parent) else {
                continue;
            };
            match flags.get_mut(&parent) {
                Some(theirs) => {
                    if *theirs & STALE == 0 && mine & STALE != 0 {
                        live -= 1;
                    }
                    *theirs |= mine;
                }
                None => {
                    flags.insert(parent, mine);
                    queue.push(*seq);
                    waiting.insert(*seq, parent);
                    live += usize::from(mine & STALE == 0);
                }
            }
        }
    }
    bases.sort_by_key(ObjectId::to_hex);
    Ok(bases)
}
