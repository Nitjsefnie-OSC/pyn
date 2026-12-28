//! Commit listings walked from the waiting commits at their corrected times, reading only what a page reaches.

use std::collections::{BTreeSet, HashMap, HashSet};

use pyn_core::log_order::{CommitCursor, LogNode, LogQueue, Queued, corrected_times};
use pyn_core::{CommitFilter, CommitListing, ObjectId, PynError, RepoId, Result};
use sqlx::{AssertSqlSafe, PgPool, Row};

use crate::num::{row_limit, stored};
use crate::{ANCESTORS, LOG_CHUNK, PgMetadataStore, db, object_id};

/// Commits read below the ones asked for, doubling with each read.
const FIRST_WINDOW: usize = 64;
const LAST_WINDOW: usize = 4096;
/// Reads of a window before the rest of the repository is read at once.
const MAX_WINDOWS: usize = 12;

/// The corrected times the commit index keeps, by commit.
type Times = HashMap<ObjectId, i64>;

/// Every commit reachable from `tip` (all of them when `None`), newest stored first, at its committer time, and the
/// kept corrected times when each has one.
pub(crate) async fn read_all(
    pool: &PgPool,
    repo: &RepoId,
    tip: Option<&ObjectId>,
) -> Result<(Vec<LogNode>, Option<Times>)> {
    let rows = sqlx::query(AssertSqlSafe(format!(
        "{ANCESTORS}
         SELECT c.id, c.parents, EXTRACT(EPOCH FROM c.created_at)::bigint AS time, i.log_time FROM commits c
         LEFT JOIN commit_index i ON i.repo = c.repo AND i.commit_id = c.id
         WHERE c.repo = $2 AND ($1::text IS NULL OR c.id IN (SELECT id FROM anc))
         ORDER BY c.seq DESC"
    )))
    .bind(tip.map(ObjectId::to_hex))
    .bind(repo.as_str())
    .fetch_all(pool)
    .await
    .map_err(db)?;
    let mut nodes = Vec::with_capacity(rows.len());
    let mut times = Some(HashMap::with_capacity(rows.len()));
    for row in &rows {
        let id = object_id(&row.get::<String, _>("id"), "commit id")?;
        nodes.push((id, row.get::<i64, _>("time"), parents_of(row)?));
        match (row.get::<Option<i64>, _>("log_time"), &mut times) {
            (Some(at), Some(times)) => {
                times.insert(id, at);
            }
            _ => times = None,
        }
    }
    Ok((nodes, times))
}

fn parents_of(row: &sqlx::postgres::PgRow) -> Result<Vec<ObjectId>> {
    row.get::<Vec<String>, _>("parents")
        .iter()
        .map(|p| object_id(p, "commit parent"))
        .collect()
}

/// The commits a range's `to` has, walked down only as far as asked: a parent's number is below its child's.
struct Excluded<'a> {
    pool: &'a PgPool,
    repo: &'a RepoId,
    /// Those whose parents have been read, and those reached and still to be expanded.
    expanded: HashSet<u64>,
    frontier: BTreeSet<u64>,
}

impl<'a> Excluded<'a> {
    async fn new(pool: &'a PgPool, repo: &'a RepoId, to: &ObjectId) -> Result<Self> {
        let number: Option<i64> =
            sqlx::query_scalar("SELECT seq FROM commits WHERE repo = $1 AND id = $2")
                .bind(repo.as_str())
                .bind(to.to_hex())
                .fetch_optional(pool)
                .await
                .map_err(db)?;
        let frontier = number.map(|n| stored(n, "commit number")).transpose()?;
        Ok(Self {
            pool,
            repo,
            expanded: HashSet::new(),
            frontier: frontier.into_iter().collect(),
        })
    }

    /// Reads far enough to answer `contains` for every number from `floor` up.
    async fn reach(&mut self, floor: u64) -> Result<()> {
        let start: Vec<i64> = self
            .frontier
            .range(floor..)
            .filter_map(|n| i64::try_from(*n).ok())
            .collect();
        if start.is_empty() {
            return Ok(());
        }
        let found: Vec<i64> = sqlx::query_scalar(
            "WITH RECURSIVE ex(seq, parents) AS (
                 SELECT seq, parents FROM commits WHERE repo = $1 AND seq = ANY($2)
                 UNION
                 SELECT c.seq, c.parents FROM ex CROSS JOIN LATERAL unnest(ex.parents) AS p(id)
                 JOIN commits c ON c.repo = $1 AND c.id = p.id
                 WHERE ex.seq >= $3
             )
             SELECT seq FROM ex",
        )
        .bind(self.repo.as_str())
        .bind(start)
        .bind(i64::try_from(floor).unwrap_or(i64::MAX))
        .fetch_all(self.pool)
        .await
        .map_err(db)?;
        for number in found {
            let number = stored(number, "commit number")?;
            if number >= floor {
                self.frontier.remove(&number);
                self.expanded.insert(number);
            } else {
                self.frontier.insert(number);
            }
        }
        Ok(())
    }

    fn contains(&self, number: u64) -> bool {
        self.expanded.contains(&number) || self.frontier.contains(&number)
    }

    /// Whether all of `numbers` are held, so nothing below them is left to list.
    async fn covers(&mut self, mut numbers: Vec<u64>) -> Result<bool> {
        numbers.sort_unstable_by(|a, b| b.cmp(a));
        // Blocks double, so many waiting commits take few reads and a listable one near the top ends early.
        let (mut left, mut size) = (numbers.as_slice(), 1);
        while !left.is_empty() {
            let (block, rest) = left.split_at(size.min(left.len()));
            if let Some(lowest) = block.last() {
                self.reach(*lowest).await?;
            }
            if !block.iter().all(|n| self.contains(*n)) {
                return Ok(false);
            }
            (left, size) = (rest, size * 2);
        }
        Ok(true)
    }
}

struct Commits<'a> {
    pool: &'a PgPool,
    repo: &'a RepoId,
    window: usize,
    windows: usize,
    read: HashMap<ObjectId, Queued>,
    numbered: HashMap<u64, ObjectId>,
    complete: bool,
}

impl Commits<'_> {
    fn keep(&mut self, id: ObjectId, node: Queued) {
        self.numbered.insert(node.number, id);
        self.read.insert(id, node);
    }

    /// Reads those of the commits named by `ids` and `numbers` not read yet; the stored ones are in `read` after.
    async fn load(&mut self, ids: &[ObjectId], numbers: &[u64]) -> Result<()> {
        let ids: Vec<String> = ids
            .iter()
            .filter(|id| !self.read.contains_key(id))
            .map(ObjectId::to_hex)
            .collect();
        let numbers: Vec<i64> = numbers
            .iter()
            .filter(|n| !self.numbered.contains_key(n))
            .filter_map(|n| i64::try_from(*n).ok())
            .collect();
        if self.complete || (ids.is_empty() && numbers.is_empty()) {
            return Ok(());
        }
        if self.windows == MAX_WINDOWS {
            return self.load_rest().await;
        }
        self.windows += 1;
        let rows = sqlx::query(
            "WITH named(seq) AS (SELECT seq FROM commits WHERE repo = $1 AND (id = ANY($2) OR seq = ANY($3))),
             wanted(seq) AS (
                 SELECT seq FROM named
                 UNION (SELECT seq FROM commits WHERE repo = $1 AND seq < (SELECT max(seq) FROM named)
                        AND seq NOT IN (SELECT unnest($5::bigint[])) ORDER BY seq DESC LIMIT $4)
             )
             SELECT c.seq, c.id, c.parents, i.log_time, c.seq IN (SELECT seq FROM named) AS asked FROM commits c
             LEFT JOIN commit_index i ON i.repo = c.repo AND i.commit_id = c.id
             WHERE c.repo = $1 AND c.seq = ANY(ARRAY(SELECT seq FROM wanted))",
        )
        .bind(self.repo.as_str())
        .bind(ids)
        .bind(numbers)
        .bind(row_limit(self.window))
        .bind(self.held())
        .fetch_all(self.pool)
        .await
        .map_err(db)?;
        self.window = (self.window * 2).min(LAST_WINDOW);
        let mut unindexed = false;
        for row in &rows {
            if !self.keep_row(row)? {
                unindexed |= row.get::<bool, _>("asked");
            }
        }
        if unindexed {
            self.load_all().await?;
        }
        Ok(())
    }

    fn held(&self) -> Vec<i64> {
        self.numbered
            .keys()
            .filter_map(|n| i64::try_from(*n).ok())
            .collect()
    }

    /// Keeps a row the commit index has timed; `false` for one it has not.
    fn keep_row(&mut self, row: &sqlx::postgres::PgRow) -> Result<bool> {
        let Some(time) = row.get::<Option<i64>, _>("log_time") else {
            return Ok(false);
        };
        let id = object_id(&row.get::<String, _>("id"), "commit id")?;
        let number = stored(row.get::<i64, _>("seq"), "commit number")?;
        let parents = parents_of(row)?;
        self.keep(
            id,
            Queued {
                number,
                time,
                parents,
            },
        );
        Ok(true)
    }

    /// Reads every commit not held, in one go.
    async fn load_rest(&mut self) -> Result<()> {
        let rows = sqlx::query(
            "SELECT c.seq, c.id, c.parents, i.log_time FROM commits c
             LEFT JOIN commit_index i ON i.repo = c.repo AND i.commit_id = c.id
             WHERE c.repo = $1 AND c.seq NOT IN (SELECT unnest($2::bigint[]))",
        )
        .bind(self.repo.as_str())
        .bind(self.held())
        .fetch_all(self.pool)
        .await
        .map_err(db)?;
        for row in &rows {
            if !self.keep_row(row)? {
                return self.load_all().await;
            }
        }
        self.complete = true;
        Ok(())
    }

    /// Reads the whole repository and works the times out, for while the commit index is being filled.
    async fn load_all(&mut self) -> Result<()> {
        let (nodes, _) = read_all(self.pool, self.repo, None).await?;
        let times = corrected_times(&nodes);
        let numbers: Vec<(String, i64)> =
            sqlx::query_as("SELECT id, seq FROM commits WHERE repo = $1")
                .bind(self.repo.as_str())
                .fetch_all(self.pool)
                .await
                .map_err(db)?;
        let numbers: HashMap<String, i64> = numbers.into_iter().collect();
        for (id, committed, parents) in nodes {
            let Some(number) = numbers.get(&id.to_hex()) else {
                continue;
            };
            let number = stored(*number, "commit number")?;
            let time = times.get(&id).copied().unwrap_or(committed);
            self.keep(
                id,
                Queued {
                    number,
                    time,
                    parents,
                },
            );
        }
        self.complete = true;
        Ok(())
    }

    /// Takes the next waiting commit, reading its parents first.
    async fn advance(&mut self, queue: &mut LogQueue) -> Result<Option<ObjectId>> {
        let Some(id) = queue.peek() else {
            return Ok(None);
        };
        let parents = self
            .read
            .get(&id)
            .map_or_else(Vec::new, |n| n.parents.clone());
        self.load(&parents, &[]).await?;
        Ok(queue.advance(&self.read))
    }
}

impl PgMetadataStore {
    /// A page of the matches reachable from `tip`, for a filter without a path.
    pub(crate) async fn walk_page(
        &self,
        repo: &RepoId,
        tip: &ObjectId,
        before: Option<&CommitCursor>,
        filter: &CommitFilter,
        limit: usize,
    ) -> Result<CommitListing> {
        let mut commits = Commits {
            pool: self.pool(),
            repo,
            window: FIRST_WINDOW,
            windows: 0,
            read: HashMap::new(),
            numbered: HashMap::new(),
            complete: false,
        };
        let mut queue = LogQueue::default();
        if let Some(CommitCursor::Waiting(numbers)) = before {
            commits.load(&[], numbers).await?;
            for number in numbers {
                let found = commits.numbered.get(number);
                let found = found.and_then(|id| Some((*id, commits.read.get(id)?)));
                let (id, node) = found.ok_or_else(|| {
                    PynError::InvalidRequest("invalid commit cursor: unknown commit".into())
                })?;
                queue.push(id, node.number, node.time);
            }
        } else {
            commits.load(std::slice::from_ref(tip), &[]).await?;
            if let Some(node) = commits.read.get(tip) {
                queue.push(*tip, node.number, node.time);
            }
        }
        if let Some(CommitCursor::After(last)) = before {
            while commits
                .advance(&mut queue)
                .await?
                .is_some_and(|id| id != *last)
            {}
        }
        let mut excluded = match &filter.exclude {
            Some(to) => Some(Excluded::new(self.pool(), repo, to).await?),
            None => None,
        };
        let mut out = Vec::new();
        let mut size = limit.saturating_add(1);
        loop {
            let mut from = queue.clone();
            let mut batch = Vec::new();
            while batch.len() < size
                && let Some(id) = commits.advance(&mut queue).await?
            {
                batch.push(id);
            }
            if batch.is_empty() {
                return Ok(CommitListing {
                    commits: out,
                    next: None,
                });
            }
            if let Some(excluded) = &mut excluded {
                let number = |id: &ObjectId| commits.read.get(id).map(|n| n.number);
                if let Some(floor) = batch.iter().filter_map(&number).min() {
                    excluded.reach(floor).await?;
                }
                batch.retain(|id| number(id).is_none_or(|n| !excluded.contains(n)));
            }
            let batch: Vec<String> = batch.iter().map(ObjectId::to_hex).collect();
            let mut found = self.commits_in_order(repo, &batch, Some(filter)).await?;
            let room = limit - out.len();
            if let Some(unlisted) = found.get(room).map(|c| c.id) {
                while from.peek().is_some_and(|id| id != unlisted) {
                    from.advance(&commits.read);
                }
                found.truncate(room);
                out.extend(found);
                let last = out.last().map(|c| c.id);
                return Ok(CommitListing {
                    commits: out,
                    next: Some(CommitCursor::resume(from.waiting(), last)),
                });
            }
            out.extend(found);
            if let Some(excluded) = &mut excluded
                && excluded.covers(queue.waiting()).await?
            {
                return Ok(CommitListing {
                    commits: out,
                    next: None,
                });
            }
            size = LOG_CHUNK;
        }
    }
}
