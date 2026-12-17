use crate::db::serialize_serde;
use crate::error::ApiError;
use crate::models::{GroupMember, SHARED_MEMBER};
use crate::telemetry::{metrics, traced};
use chrono::{DateTime, Utc};
use deadpool_postgres::Pool;
use futures_util::stream::{self, StreamExt};
use opentelemetry::KeyValue;
use std::collections::HashMap;
use std::sync::OnceLock;
use tokio::sync::mpsc;
use tokio::time::{self, Duration, Instant};
use tracing::Instrument;

static BATCH_SIZE: usize = 5000;
static CHUNK_SIZE: usize = 50;

/// Number of columns per member update row. With 16 columns, the PostgreSQL
/// parameter-count limit (65,535) allows a maximum chunk size of 65535 / 16 =
/// 4095 rows when using the VALUES approach.
const COLUMNS_PER_ROW: usize = 16;

pub async fn background_worker(
    pool: Pool,
    mut rx: mpsc::Receiver<GroupMember>,
    notify: Option<mpsc::Sender<()>>,
) {
    let batch_timeout = Duration::from_millis(50);

    loop {
        let mut buffer: Vec<GroupMember> = Vec::with_capacity(BATCH_SIZE);

        // Wait for the first message(s). 0 means the channel is closed and empty.
        if rx.recv_many(&mut buffer, BATCH_SIZE).await == 0 {
            break;
        }

        // Keep draining until the batch is full or the window closes.
        // recv_many takes everything already queued in one call and is
        // cancel-safe, so a timeout never loses a message.
        let deadline = Instant::now() + batch_timeout;
        while buffer.len() < BATCH_SIZE {
            let limit = BATCH_SIZE - buffer.len();
            match time::timeout_at(deadline, rx.recv_many(&mut buffer, limit)).await {
                Ok(n) if n > 0 => {}
                // Window closed, or channel closed (flush now; the next recv_many exits).
                _ => break,
            }
        }

        let span = crate::root_span!(
            crate::telemetry::should_sample(),
            "update_batcher.flush",
            batch.received = buffer.len(),
            batch.deduplicated = tracing::field::Empty,
        );
        flush_batch(&pool, buffer).instrument(span).await;

        if let Some(ref notify_tx) = notify {
            let _ = notify_tx.send(()).await;
        }
    }
}

/// Write one collected batch to the database.
async fn flush_batch(pool: &Pool, buffer: Vec<GroupMember>) {
    let started = Instant::now();
    let m = metrics();
    m.batch_items
        .record(buffer.len() as u64, &[KeyValue::new("stage", "received")]);

    // Coalesce shared-bank updates from the raw buffer BEFORE per-member
    // deduplication. merge_group_member independently overwrites
    // shared_bank and last_updated, so a later partial update (no
    // shared_bank) can replace the timestamp while retaining an earlier
    // shared_bank value. Coalescing from the raw buffer keeps each
    // item's shared_bank and last_updated coupled, preventing a
    // mismatched timestamp from selecting a stale snapshot.
    let shared_bank_updates = coalesce_shared_bank_updates(&buffer);

    let mut filtered_buffer = deduplicate_batch(buffer);
    m.batch_items.record(
        filtered_buffer.len() as u64,
        &[KeyValue::new("stage", "deduplicated")],
    );
    tracing::Span::current().record("batch.deduplicated", filtered_buffer.len());

    // Process the batch in chunks, one pool connection per chunk, leaving
    // one connection spare as headroom.
    let pool_status = pool.status();
    let max_concurrency = pool_status.max_size.saturating_sub(1).max(1);

    let mut remaining = std::mem::take(&mut filtered_buffer);
    let mut chunks: Vec<Vec<GroupMember>> = Vec::new();
    while !remaining.is_empty() {
        let take = remaining.len().min(CHUNK_SIZE);
        chunks.push(remaining.drain(..take).collect());
    }

    // process_chunk logs and counts its own failures.
    stream::iter(chunks)
        .for_each_concurrent(max_concurrency, |chunk| process_chunk(pool, chunk))
        .await;

    // Shared banks are written after all chunks complete, so no chunk
    // touches a shared-bank row concurrently.
    if !shared_bank_updates.is_empty() {
        if let Err(e) = process_shared_bank_updates(pool, &shared_bank_updates).await {
            record_batch_error("shared_bank");
            tracing::error!(
                group_count = shared_bank_updates.len(),
                error = %e,
                "shared bank update failed",
            );
        }
    }

    m.batch_duration
        .record(started.elapsed().as_secs_f64(), &[]);
}

/// Deduplicate and coalesce member updates by (group_id, lowercased name).
/// member_name is citext, so names differing only in case are the same row.
/// Merging preserves non-None fields from newer updates while keeping
/// values from older updates for fields that are None in the newer one.
/// Results are sorted by (group_id, name) for deterministic processing.
fn deduplicate_batch(buffer: Vec<GroupMember>) -> Vec<GroupMember> {
    let mut dedup_map: HashMap<(i64, String), GroupMember> = HashMap::new();
    for item in buffer {
        if let Some(group_id) = item.group_id {
            let key = (group_id, item.name.to_lowercase());
            match dedup_map.get_mut(&key) {
                Some(existing) => merge_group_member(existing, &item),
                None => {
                    dedup_map.insert(key, item);
                }
            }
        }
    }

    let mut filtered_buffer: Vec<GroupMember> = dedup_map.into_values().collect();
    filtered_buffer.sort_by(|a, b| {
        a.group_id
            .unwrap_or(0)
            .cmp(&b.group_id.unwrap_or(0))
            .then_with(|| a.name.cmp(&b.name))
    });
    filtered_buffer
}

/// Coalesce shared-bank updates to one latest snapshot per group
/// across the entire batch. Uses last_updated for temporal ordering;
/// ties fall back to (group_id, name) sort order from the input.
fn coalesce_shared_bank_updates(members: &[GroupMember]) -> Vec<(i64, Vec<i32>)> {
    let mut latest: HashMap<i64, (Option<DateTime<Utc>>, Vec<i32>)> = HashMap::new();
    for m in members {
        if let (Some(shared_bank), Some(group_id)) = (&m.shared_bank, m.group_id) {
            let should_update = match latest.get(&group_id) {
                Some((existing_ts, _)) => m.last_updated >= *existing_ts,
                None => true,
            };
            if should_update {
                latest.insert(group_id, (m.last_updated, shared_bank.clone()));
            }
        }
    }
    let mut result: Vec<(i64, Vec<i32>)> = latest
        .into_iter()
        .map(|(gid, (_, bank))| (gid, bank))
        .collect();
    result.sort_by_key(|(gid, _)| *gid);
    result
}

/// Indices of the chunk's members with a non-empty deposit. Deposit arrays
/// are validated as item/quantity pairs at the HTTP boundary.
fn depositor_indices(chunk: &[GroupMember]) -> Vec<usize> {
    chunk
        .iter()
        .enumerate()
        .filter(|(_, m)| m.deposited.as_ref().is_some_and(|d| !d.is_empty()))
        .map(|(i, _)| i)
        .collect()
}

/// Add item/quantity pairs into per-item totals.
fn add_pairs(totals: &mut HashMap<i32, i64>, pairs: &[i32]) {
    for &[item_id, quantity] in pairs.as_chunks::<2>().0 {
        let qty = totals.entry(item_id).or_insert(0);
        *qty = qty.saturating_add(quantity as i64);
    }
}

/// Append totals to `out` as pairs sorted by item id, skipping item 0 and
/// non-positive quantities.
fn push_sorted_pairs(out: &mut Vec<i32>, totals: HashMap<i32, i64>) {
    let mut sorted: Vec<_> = totals
        .into_iter()
        .filter(|&(item_id, qty)| item_id != 0 && qty > 0)
        .collect();
    sorted.sort_unstable_by_key(|&(item_id, _)| item_id);
    out.reserve(sorted.len() * 2);
    for (item_id, qty) in sorted {
        out.push(item_id);
        out.push(qty as i32);
    }
}

fn merge_deposited(older: &[i32], newer: &[i32]) -> Vec<i32> {
    let mut totals = HashMap::new();
    add_pairs(&mut totals, older);
    add_pairs(&mut totals, newer);
    let mut result = Vec::new();
    push_sorted_pairs(&mut result, totals);
    result
}

/// Add deposits to a bank: items already in the bank grow in place, new
/// items are appended sorted by item id.
fn add_deposits(bank: &mut Vec<i32>, deposited: &[i32]) {
    let mut totals = HashMap::new();
    add_pairs(&mut totals, deposited);
    for [item_id, qty] in bank.as_chunks_mut::<2>().0 {
        if let Some(dep) = totals.remove(item_id) {
            *qty = (*qty as i64).saturating_add(dep) as i32;
        }
    }
    push_sorted_pairs(bank, totals);
}

fn merge_group_member(older: &mut GroupMember, newer: &GroupMember) {
    if newer.stats.is_some() {
        older.stats = newer.stats.clone();
    }
    if newer.coordinates.is_some() {
        older.coordinates = newer.coordinates.clone();
    }
    if newer.skills.is_some() {
        older.skills = newer.skills.clone();
    }
    if newer.quests.is_some() {
        older.quests = newer.quests.clone();
    }
    if newer.inventory.is_some() {
        older.inventory = newer.inventory.clone();
    }
    if newer.equipment.is_some() {
        older.equipment = newer.equipment.clone();
    }
    if newer.bank.is_some() {
        older.bank = newer.bank.clone();
    }
    if newer.rune_pouch.is_some() {
        older.rune_pouch = newer.rune_pouch.clone();
    }
    if newer.interacting.is_some() {
        older.interacting = newer.interacting.clone();
    }
    if newer.seed_vault.is_some() {
        older.seed_vault = newer.seed_vault.clone();
    }
    if newer.diary_vars.is_some() {
        older.diary_vars = newer.diary_vars.clone();
    }
    if newer.collection_log_v2.is_some() {
        older.collection_log_v2 = newer.collection_log_v2.clone();
    }
    if newer.potion_storage.is_some() {
        older.potion_storage = newer.potion_storage.clone();
    }
    if newer.playtime.is_some() {
        older.playtime = newer.playtime;
    }

    if let Some(newer_deposited) = &newer.deposited {
        match &older.deposited {
            Some(older_deposited) => {
                older.deposited = Some(merge_deposited(older_deposited, newer_deposited));
            }
            None => {
                older.deposited = Some(newer_deposited.clone());
            }
        }
    }

    if newer.shared_bank.is_some() {
        older.shared_bank = newer.shared_bank.clone();
    }

    if newer.last_updated.is_some() {
        older.last_updated = newer.last_updated;
    }

    older.name = newer.name.clone();
    older.group_id = newer.group_id;
}

/// Set the shared-bank member's ($2) `bank` for each (group_id, start, end)
/// row. All banks are sent as one binary int4[] ($3) and each row takes its
/// slice [start:end]. This avoids text-encoding banks in Rust and parsing
/// them in Postgres. The bank_last_update trigger stamps changed banks.
const SET_SHARED_BANKS_SQL: &str = r#"UPDATE groupironman.members AS a
SET bank = ($3::int4[])[t.s:t.e]
FROM UNNEST($1::int8[], $4::int4[], $5::int4[]) AS t(group_id, s, e)
WHERE a.group_id = t.group_id AND a.member_name = $2::text::citext"#;

/// Banks packed for SET_SHARED_BANKS_SQL: one flat array plus 1-based
/// inclusive bounds per bank. An empty bank gets start = end + 1, which
/// Postgres slices to an empty array.
#[derive(Default)]
struct FlatBanks {
    flat: Vec<i32>,
    starts: Vec<i32>,
    ends: Vec<i32>,
}

impl FlatBanks {
    fn with_capacity(banks: usize, total_len: usize) -> Self {
        Self {
            flat: Vec::with_capacity(total_len),
            starts: Vec::with_capacity(banks),
            ends: Vec::with_capacity(banks),
        }
    }

    fn push(&mut self, bank: &[i32]) {
        self.starts.push(self.flat.len() as i32 + 1);
        self.flat.extend_from_slice(bank);
        self.ends.push(self.flat.len() as i32);
    }
}

static VALUES_STATEMENTS: OnceLock<HashMap<usize, String>> = OnceLock::new();

fn build_values_statement(size: usize) -> String {
    let values = (0..size)
        .map(|row| {
            let offset = row * COLUMNS_PER_ROW;
            format!(
                "(${}::int8,${}::text,${}::int4[],${}::int4[],${}::int4[],${}::bytea,${}::int4[],${}::int4[],${}::int4[],${}::int4[],${}::text,${}::int4[],${}::int4[],${}::int4[],${}::int4[],${}::int8)",
                offset + 1,
                offset + 2,
                offset + 3,
                offset + 4,
                offset + 5,
                offset + 6,
                offset + 7,
                offset + 8,
                offset + 9,
                offset + 10,
                offset + 11,
                offset + 12,
                offset + 13,
                offset + 14,
                offset + 15,
                offset + 16,
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    format!(
        r#"
UPDATE groupironman.members AS a SET
  stats = COALESCE(b.stats, a.stats),
  coordinates = COALESCE(b.coordinates, a.coordinates),
  skills = COALESCE(b.skills, a.skills),
  quests = COALESCE(b.quests, a.quests),
  inventory = COALESCE(b.inventory, a.inventory),
  equipment = COALESCE(b.equipment, a.equipment),
  bank = COALESCE(b.bank, a.bank),
  rune_pouch = COALESCE(b.rune_pouch, a.rune_pouch),
  interacting = COALESCE(b.interacting, a.interacting),
  seed_vault = COALESCE(b.seed_vault, a.seed_vault),
  diary_vars = COALESCE(b.diary_vars, a.diary_vars),
  collection_log = COALESCE(b.collection_log, a.collection_log),
  potion_storage = COALESCE(b.potion_storage, a.potion_storage),
  playtime_seconds = COALESCE(b.playtime, a.playtime_seconds)
FROM (VALUES {values}) AS b(
  group_id, member_name, stats, coordinates, skills, quests, inventory,
  equipment, bank, rune_pouch, interacting, seed_vault, diary_vars, collection_log,
  potion_storage, playtime
)
WHERE a.group_id = b.group_id AND a.member_name = b.member_name::citext
"#
    )
}

fn values_statement(size: usize) -> &'static str {
    let map = VALUES_STATEMENTS.get_or_init(|| {
        let mut m = HashMap::new();
        for s in 1..=CHUNK_SIZE {
            m.insert(s, build_values_statement(s));
        }
        m
    });
    map.get(&size).map(|s| s.as_str()).unwrap_or_else(|| {
        tracing::error!(
            chunk_size = size,
            "values_statement: chunk size exceeds precomputed range",
        );
        Box::leak(build_values_statement(size).into_boxed_str())
    })
}

/// Count a failed batch stage.
fn record_batch_error(stage: &'static str) {
    metrics()
        .batch_errors
        .add(1, &[KeyValue::new("stage", stage)]);
}

async fn process_chunk(pool: &Pool, mut chunk: Vec<GroupMember>) {
    let span = crate::child_span!(
        "update_batcher.chunk",
        chunk_size = chunk.len(),
        db.system.name = "postgresql"
    );
    async move {
        let chunk_size = chunk.len();

        // Each failure is tagged with the stage it happened in, and handled
        // once below.
        let result: Result<(), (&'static str, ApiError)> = async {
            let mut client = pool.get().await.map_err(|e| ("checkout", e.into()))?;
            let update_stmt = client
                .prepare_cached(values_statement(chunk_size))
                .await
                .map_err(|e| ("prepare", e.into()))?;

            write_chunk(&mut client, &update_stmt, &mut chunk)
                .await
                .map_err(|e| ("bulk_update", e))
        }
        .await;

        if let Err((stage, e)) = result {
            record_batch_error(stage);
            tracing::error!(chunk_size, stage, error = %e, "chunk write failed");
        }
    }
    .instrument(span)
    .await
}

async fn write_chunk(
    client: &mut deadpool_postgres::Client,
    update_stmt: &tokio_postgres::Statement,
    chunk: &mut [GroupMember],
) -> Result<(), ApiError> {
    let depositors = depositor_indices(chunk);
    if depositors.is_empty() {
        return execute_member_update(&*client, update_stmt, chunk).await;
    }
    // Lock the depositing members' rows, fold deposits into their bank, and
    // write everything with the one member UPDATE, all in one transaction.
    let transaction = client.transaction().await?;
    apply_deposits(&transaction, chunk, &depositors).await?;
    execute_member_update(&transaction, update_stmt, chunk).await?;
    transaction.commit().await?;
    Ok(())
}

async fn execute_member_update<C: deadpool_postgres::GenericClient>(
    client: &C,
    stmt: &tokio_postgres::Statement,
    buffer: &[GroupMember],
) -> Result<(), ApiError> {
    let interacting_storage: Vec<Option<String>> = buffer
        .iter()
        .map(|member_data| serialize_serde(&member_data.interacting).unwrap_or_default())
        .collect();
    let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
        Vec::with_capacity(COLUMNS_PER_ROW * buffer.len());
    for (index, member_data) in buffer.iter().enumerate() {
        params.push(&member_data.group_id);
        params.push(&member_data.name);
        params.push(&member_data.stats);
        params.push(&member_data.coordinates);
        params.push(&member_data.skills);
        params.push(&member_data.quests);
        params.push(&member_data.inventory);
        params.push(&member_data.equipment);
        params.push(&member_data.bank);
        params.push(&member_data.rune_pouch);
        params.push(&interacting_storage[index]);
        params.push(&member_data.seed_vault);
        params.push(&member_data.diary_vars);
        params.push(&member_data.collection_log_v2);
        params.push(&member_data.potion_storage);
        params.push(&member_data.playtime);
    }
    client.execute(stmt, &params).await?;
    Ok(())
}

/// Lock the bank rows of the members at `depositors` (indices from
/// depositor_indices; SELECT FOR UPDATE in (group_id, member_name) order)
/// and replace each such member's `bank` field with its bank plus the
/// deposits. The base is the bank uploaded in this batch if there is one,
/// else the stored bank.
async fn apply_deposits(
    transaction: &deadpool_postgres::Transaction<'_>,
    chunk: &mut [GroupMember],
    depositors: &[usize],
) -> Result<(), ApiError> {
    let select_stmt = transaction
        .prepare_cached(
            r#"SELECT t.ord, a.bank
FROM groupironman.members a
JOIN UNNEST($1::int8[], $2::text[]) WITH ORDINALITY AS t(group_id, member_name, ord)
ON a.group_id = t.group_id AND a.member_name = t.member_name::citext
ORDER BY a.group_id, a.member_name
FOR UPDATE"#,
        )
        .await?;
    let rows = {
        let (group_ids, member_names): (Vec<Option<i64>>, Vec<&str>) = depositors
            .iter()
            .map(|&i| (chunk[i].group_id, chunk[i].name.as_str()))
            .unzip();
        transaction
            .query(&select_stmt, &[&group_ids, &member_names])
            .await?
    };

    // Stored bank per depositor, by position; None if the member's row is missing.
    let mut stored_banks: Vec<Option<Vec<i32>>> = vec![None; depositors.len()];
    for row in &rows {
        let ord: i64 = row.try_get(0)?;
        let bank: Option<Vec<i32>> = row.try_get(1)?;
        stored_banks[ord as usize - 1] = Some(bank.unwrap_or_default());
    }

    for (&i, stored) in depositors.iter().zip(stored_banks) {
        let member = &mut chunk[i];
        let Some(stored) = stored else {
            tracing::warn!(
                group_id = member.group_id,
                member_name = %member.name,
                "deposit for unknown member skipped",
            );
            continue;
        };
        let mut bank = member.bank.take().unwrap_or(stored);
        add_deposits(&mut bank, member.deposited.as_deref().unwrap_or_default());
        member.bank = Some(bank);
    }
    Ok(())
}

/// Write coalesced shared-bank updates in one atomic set-based UPDATE.
/// coalesce_shared_bank_updates yields at most one entry per group, so each
/// target row matches exactly one UNNEST row. Empty `updates` is a no-op.
async fn process_shared_bank_updates(
    pool: &Pool,
    updates: &[(i64, Vec<i32>)],
) -> Result<(), ApiError> {
    if updates.is_empty() {
        return Ok(());
    }
    traced(
        crate::child_span!("update_batcher.shared_bank", group_count = updates.len()),
        async move {
            let group_ids: Vec<i64> = updates.iter().map(|(group_id, _)| *group_id).collect();
            let total_len = updates.iter().map(|(_, bank)| bank.len()).sum();
            let mut banks = FlatBanks::with_capacity(updates.len(), total_len);
            for (_, bank) in updates {
                banks.push(bank);
            }

            let client = pool.get().await?;
            let stmt = client.prepare_cached(SET_SHARED_BANKS_SQL).await?;

            client
                .execute(
                    &stmt,
                    &[
                        &group_ids,
                        &SHARED_MEMBER,
                        &banks.flat,
                        &banks.starts,
                        &banks.ends,
                    ],
                )
                .await
                .map_err(ApiError::UpdateGroupMemberError)?;

            Ok(())
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::GroupMember;
    use chrono::DateTime;

    fn pairs_to_map(pairs: &[i32]) -> HashMap<i32, i32> {
        pairs
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[k, v]| (k, v))
            .collect()
    }

    fn make_member(group_id: Option<i64>, name: &str) -> GroupMember {
        GroupMember {
            group_id,
            name: name.to_string(),
            stats: None,
            coordinates: None,
            skills: None,
            quests: None,
            inventory: None,
            equipment: None,
            bank: None,
            shared_bank: None,
            rune_pouch: None,
            interacting: None,
            seed_vault: None,
            deposited: None,
            diary_vars: None,
            collection_log_v2: None,
            potion_storage: None,
            playtime: None,
            last_updated: None,
        }
    }

    // -- merge_deposited --

    #[test]
    fn test_merge_deposited_disjoint_items() {
        let older = vec![1, 5, 2, 10];
        let newer = vec![3, 7, 4, 2];
        let result = merge_deposited(&older, &newer);
        let map = pairs_to_map(&result);
        assert_eq!(map.get(&1), Some(&5));
        assert_eq!(map.get(&2), Some(&10));
        assert_eq!(map.get(&3), Some(&7));
        assert_eq!(map.get(&4), Some(&2));
    }

    #[test]
    fn test_merge_deposited_same_item_accumulates() {
        let older = vec![1, 5];
        let newer = vec![1, 3];
        let result = merge_deposited(&older, &newer);
        let map = pairs_to_map(&result);
        assert_eq!(map.get(&1), Some(&8));
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn test_merge_deposited_filters_zero_item_id() {
        let older = vec![0, 5];
        let newer = vec![1, 3];
        let result = merge_deposited(&older, &newer);
        let map = pairs_to_map(&result);
        assert!(!map.contains_key(&0));
        assert_eq!(map.get(&1), Some(&3));
    }

    #[test]
    fn test_merge_deposited_filters_zero_quantity() {
        let older = vec![1, 0];
        let newer = vec![2, 5];
        let result = merge_deposited(&older, &newer);
        let map = pairs_to_map(&result);
        assert!(!map.contains_key(&1));
        assert_eq!(map.get(&2), Some(&5));
    }

    #[test]
    fn test_merge_deposited_empty_inputs() {
        let result = merge_deposited(&[], &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_merge_deposited_saturating_add_prevents_overflow() {
        let older = vec![1, i32::MAX];
        let newer = vec![1, i32::MAX];
        let result = merge_deposited(&older, &newer);
        let map = pairs_to_map(&result);
        // i32::MAX + i32::MAX = 4294967294 (i64), which truncates to -2 as i32.
        // The saturating_add on i64 prevents i64 overflow; the as i32 cast
        // is expected to truncate since the accumulated value exceeds i32::MAX.
        assert_eq!(
            map.get(&1),
            Some(&((i32::MAX as i64 + i32::MAX as i64) as i32))
        );
    }

    // -- merge_group_member --

    #[test]
    fn test_merge_group_member_newer_none_preserves_older() {
        let mut older = make_member(Some(1), "alice");
        older.stats = Some(vec![1, 2, 3]);
        older.skills = Some(vec![4, 5, 6]);

        let newer = make_member(Some(1), "alice");
        merge_group_member(&mut older, &newer);

        assert_eq!(older.stats, Some(vec![1, 2, 3]));
        assert_eq!(older.skills, Some(vec![4, 5, 6]));
    }

    #[test]
    fn test_merge_group_member_newer_some_overwrites() {
        let mut older = make_member(Some(1), "alice");
        older.stats = Some(vec![1, 2, 3]);

        let mut newer = make_member(Some(1), "alice");
        newer.stats = Some(vec![7, 8, 9]);

        merge_group_member(&mut older, &newer);
        assert_eq!(older.stats, Some(vec![7, 8, 9]));
    }

    #[test]
    fn test_merge_group_member_partial_updates_dont_lose_fields() {
        let mut older = make_member(Some(1), "alice");
        older.stats = Some(vec![1, 2, 3]);

        let mut newer = make_member(Some(1), "alice");
        newer.skills = Some(vec![10, 20, 30]);

        merge_group_member(&mut older, &newer);
        assert_eq!(older.stats, Some(vec![1, 2, 3]));
        assert_eq!(older.skills, Some(vec![10, 20, 30]));
    }

    #[test]
    fn test_merge_group_member_deposited_accumulates() {
        let mut older = make_member(Some(1), "alice");
        older.deposited = Some(vec![1, 5]);

        let mut newer = make_member(Some(1), "alice");
        newer.deposited = Some(vec![1, 3, 2, 7]);

        merge_group_member(&mut older, &newer);
        let deposited = older.deposited.as_ref().unwrap();
        let map = pairs_to_map(deposited);
        assert_eq!(map.get(&1), Some(&8));
        assert_eq!(map.get(&2), Some(&7));
    }

    #[test]
    fn test_merge_group_member_deposited_newer_only() {
        let mut older = make_member(Some(1), "alice");

        let mut newer = make_member(Some(1), "alice");
        newer.deposited = Some(vec![5, 10]);

        merge_group_member(&mut older, &newer);
        assert_eq!(older.deposited, Some(vec![5, 10]));
    }

    #[test]
    fn test_merge_group_member_shared_bank_overwrites() {
        let mut older = make_member(Some(1), "alice");
        older.shared_bank = Some(vec![1, 2, 3]);

        let mut newer = make_member(Some(1), "alice");
        newer.shared_bank = Some(vec![9, 8, 7]);

        merge_group_member(&mut older, &newer);
        assert_eq!(older.shared_bank, Some(vec![9, 8, 7]));
    }

    #[test]
    fn test_merge_group_member_potion_storage_overwrites() {
        let mut older = make_member(Some(1), "alice");
        older.potion_storage = Some(vec![101, 4]);

        let mut newer = make_member(Some(1), "alice");
        newer.potion_storage = Some(vec![201, 1, 202, 3]);

        merge_group_member(&mut older, &newer);
        assert_eq!(older.potion_storage, Some(vec![201, 1, 202, 3]));
    }

    #[test]
    fn test_merge_group_member_potion_storage_none_preserves_older() {
        let mut older = make_member(Some(1), "alice");
        older.potion_storage = Some(vec![101, 4]);

        let newer = make_member(Some(1), "alice");

        merge_group_member(&mut older, &newer);
        assert_eq!(older.potion_storage, Some(vec![101, 4]));
    }

    #[test]
    fn test_merge_group_member_last_updated_overwrites() {
        let mut older = make_member(Some(1), "alice");
        older.last_updated = Some(DateTime::from_timestamp(1000, 0).unwrap());

        let mut newer = make_member(Some(1), "alice");
        newer.last_updated = Some(DateTime::from_timestamp(2000, 0).unwrap());

        merge_group_member(&mut older, &newer);
        assert_eq!(
            older.last_updated,
            Some(DateTime::from_timestamp(2000, 0).unwrap())
        );
    }

    #[test]
    fn test_merge_group_member_name_and_group_id_updated() {
        let mut older = make_member(Some(1), "old_name");

        let newer = make_member(Some(2), "new_name");

        merge_group_member(&mut older, &newer);
        assert_eq!(older.name, "new_name");
        assert_eq!(older.group_id, Some(2));
    }

    // -- deduplicate_batch --

    #[test]
    fn test_deduplicate_batch_exact_key_no_collision() {
        let mut a = make_member(Some(1), "alice");
        a.stats = Some(vec![1]);
        let mut b = make_member(Some(1), "bob");
        b.stats = Some(vec![2]);
        let mut c = make_member(Some(2), "alice");
        c.stats = Some(vec![3]);

        let result = deduplicate_batch(vec![a, b, c]);
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn test_deduplicate_batch_same_key_merges() {
        let mut a = make_member(Some(1), "alice");
        a.stats = Some(vec![1]);
        let mut b = make_member(Some(1), "alice");
        b.skills = Some(vec![2]);

        let result = deduplicate_batch(vec![a, b]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].stats, Some(vec![1]));
        assert_eq!(result[0].skills, Some(vec![2]));
    }

    #[test]
    fn test_deduplicate_batch_merges_names_differing_in_case() {
        let mut a = make_member(Some(1), "alice");
        a.deposited = Some(vec![10, 3]);
        let mut b = make_member(Some(1), "ALICE");
        b.deposited = Some(vec![10, 2]);

        let result = deduplicate_batch(vec![a, b]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].deposited, Some(vec![10, 5]));
    }

    #[test]
    fn test_deduplicate_batch_none_group_id_skipped() {
        let a = make_member(None, "alice");
        let b = make_member(Some(1), "bob");

        let result = deduplicate_batch(vec![a, b]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "bob");
    }

    #[test]
    fn test_deduplicate_batch_sorted_by_group_id_then_name() {
        let a = make_member(Some(2), "zoe");
        let b = make_member(Some(1), "bob");
        let c = make_member(Some(1), "alice");

        let result = deduplicate_batch(vec![a, b, c]);
        assert_eq!(result[0].group_id, Some(1));
        assert_eq!(result[0].name, "alice");
        assert_eq!(result[1].group_id, Some(1));
        assert_eq!(result[1].name, "bob");
        assert_eq!(result[2].group_id, Some(2));
        assert_eq!(result[2].name, "zoe");
    }

    #[test]
    fn test_deduplicate_batch_empty() {
        let result: Vec<GroupMember> = deduplicate_batch(vec![]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_deduplicate_batch_multiple_merges_same_key() {
        let mut a = make_member(Some(1), "alice");
        a.stats = Some(vec![1]);
        let mut b = make_member(Some(1), "alice");
        b.skills = Some(vec![2]);
        let mut c = make_member(Some(1), "alice");
        c.inventory = Some(vec![3]);

        let result = deduplicate_batch(vec![a, b, c]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].stats, Some(vec![1]));
        assert_eq!(result[0].skills, Some(vec![2]));
        assert_eq!(result[0].inventory, Some(vec![3]));
    }

    // -- coalesce_shared_bank_updates --

    #[test]
    fn test_coalesce_shared_bank_latest_wins() {
        let mut a = make_member(Some(1), "alice");
        a.shared_bank = Some(vec![1, 2]);
        a.last_updated = Some(DateTime::from_timestamp(1000, 0).unwrap());

        let mut b = make_member(Some(1), "bob");
        b.shared_bank = Some(vec![3, 4]);
        b.last_updated = Some(DateTime::from_timestamp(2000, 0).unwrap());

        let result = coalesce_shared_bank_updates(&[a, b]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, 1);
        assert_eq!(result[0].1, vec![3, 4]);
    }

    #[test]
    fn test_coalesce_shared_bank_different_groups() {
        let mut a = make_member(Some(1), "alice");
        a.shared_bank = Some(vec![1, 2]);
        a.last_updated = Some(DateTime::from_timestamp(1000, 0).unwrap());

        let mut b = make_member(Some(2), "bob");
        b.shared_bank = Some(vec![3, 4]);
        b.last_updated = Some(DateTime::from_timestamp(2000, 0).unwrap());

        let result = coalesce_shared_bank_updates(&[a, b]);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].0, 1);
        assert_eq!(result[0].1, vec![1, 2]);
        assert_eq!(result[1].0, 2);
        assert_eq!(result[1].1, vec![3, 4]);
    }

    #[test]
    fn test_coalesce_shared_bank_none_skipped() {
        let a = make_member(Some(1), "alice");
        let result = coalesce_shared_bank_updates(&[a]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_coalesce_shared_bank_sorted_by_group_id() {
        let mut a = make_member(Some(3), "alice");
        a.shared_bank = Some(vec![1]);
        a.last_updated = Some(DateTime::from_timestamp(1000, 0).unwrap());

        let mut b = make_member(Some(1), "bob");
        b.shared_bank = Some(vec![2]);
        b.last_updated = Some(DateTime::from_timestamp(1000, 0).unwrap());

        let result = coalesce_shared_bank_updates(&[a, b]);
        assert_eq!(result[0].0, 1);
        assert_eq!(result[1].0, 3);
    }

    #[test]
    fn test_coalesce_shared_bank_equal_timestamps_last_wins() {
        let ts = DateTime::from_timestamp(1000, 0).unwrap();
        let mut a = make_member(Some(1), "alice");
        a.shared_bank = Some(vec![1, 2]);
        a.last_updated = Some(ts);

        let mut b = make_member(Some(1), "bob");
        b.shared_bank = Some(vec![3, 4]);
        b.last_updated = Some(ts);

        let result = coalesce_shared_bank_updates(&[a, b]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].1, vec![3, 4]);
    }

    #[test]
    fn test_coalesce_shared_bank_empty() {
        let result = coalesce_shared_bank_updates(&[]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_coalesce_shared_bank_picks_correct_snapshot_after_partial_merge() {
        // Regression test: merge_group_member independently overwrites
        // shared_bank and last_updated. A later partial update (no
        // shared_bank) with a newer timestamp must NOT cause the older
        // shared_bank to appear "newer" than another member's genuinely
        // newer shared_bank.
        //
        // Scenario in the raw buffer (before dedup):
        //   alice: shared_bank=[1,2], ts=1000
        //   alice: shared_bank=None, ts=3000  (partial update, no bank)
        //   bob:   shared_bank=[3,4], ts=2000
        //
        // After merge_group_member, alice would have shared_bank=[1,2]
        // but ts=3000, which would incorrectly win over bob's [3,4] at
        // ts=2000. Coalescing from the raw buffer avoids this because
        // alice's second update has no shared_bank and is skipped.
        let ts_1000 = DateTime::from_timestamp(1000, 0).unwrap();
        let ts_2000 = DateTime::from_timestamp(2000, 0).unwrap();
        let ts_3000 = DateTime::from_timestamp(3000, 0).unwrap();

        let mut alice1 = make_member(Some(1), "alice");
        alice1.shared_bank = Some(vec![1, 2]);
        alice1.last_updated = Some(ts_1000);

        let mut alice2 = make_member(Some(1), "alice");
        alice2.shared_bank = None;
        alice2.last_updated = Some(ts_3000);

        let mut bob = make_member(Some(1), "bob");
        bob.shared_bank = Some(vec![3, 4]);
        bob.last_updated = Some(ts_2000);

        // Coalescing from the raw buffer: alice2 is skipped (no shared_bank),
        // so bob's [3,4] at ts=2000 wins over alice's [1,2] at ts=1000.
        let result = coalesce_shared_bank_updates(&[alice1, alice2, bob]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, 1);
        assert_eq!(result[0].1, vec![3, 4]);
    }

    // -- depositor_indices --

    #[test]
    fn test_depositor_indices_skips_none_and_empty() {
        let mut a = make_member(Some(1), "alice");
        a.deposited = Some(vec![1, 5]);
        let b = make_member(Some(1), "bob");
        let mut c = make_member(Some(1), "carol");
        c.deposited = Some(vec![]);
        let mut d = make_member(Some(2), "dave");
        d.deposited = Some(vec![3, 7]);

        assert_eq!(depositor_indices(&[a, b, c, d]), vec![0, 3]);
    }

    // -- add_deposits --

    #[test]
    fn test_add_deposits_existing_item_grows_in_place() {
        let mut bank = vec![995, 100, 4151, 1];
        add_deposits(&mut bank, &[995, 50]);
        assert_eq!(bank, vec![995, 150, 4151, 1]);
    }

    #[test]
    fn test_add_deposits_new_items_appended_sorted() {
        let mut bank = vec![4151, 1];
        add_deposits(&mut bank, &[995, 10, 0, 5, 2, 3, 995, 5]);
        assert_eq!(bank, vec![4151, 1, 2, 3, 995, 15]);
    }

    #[test]
    fn test_add_deposits_empty_bank() {
        let mut bank = vec![];
        add_deposits(&mut bank, &[7, 1]);
        assert_eq!(bank, vec![7, 1]);
    }

    // -- FlatBanks --

    /// Slice like Postgres does: 1-based inclusive bounds, empty when
    /// start > end.
    fn pg_slice(banks: &FlatBanks, i: usize) -> &[i32] {
        let (s, e) = (banks.starts[i] as usize, banks.ends[i] as usize);
        if s > e {
            &[]
        } else {
            &banks.flat[s - 1..e]
        }
    }

    #[test]
    fn test_flat_banks_default_is_empty() {
        let banks = FlatBanks::default();
        assert!(banks.flat.is_empty());
        assert!(banks.starts.is_empty());
        assert!(banks.ends.is_empty());
    }

    #[test]
    fn test_flat_banks_single_bank() {
        let mut banks = FlatBanks::default();
        banks.push(&[995, 100, 4151, 1]);

        assert_eq!(banks.flat, vec![995, 100, 4151, 1]);
        assert_eq!(banks.starts, vec![1]);
        assert_eq!(banks.ends, vec![4]);
        assert_eq!(pg_slice(&banks, 0), &[995, 100, 4151, 1]);
    }

    #[test]
    fn test_flat_banks_empty_bank_start_is_end_plus_one() {
        let mut banks = FlatBanks::default();
        banks.push(&[]);

        assert!(banks.flat.is_empty());
        assert_eq!(banks.starts, vec![1]);
        assert_eq!(banks.ends, vec![0]);
        assert_eq!(banks.starts[0], banks.ends[0] + 1);
        assert!(pg_slice(&banks, 0).is_empty());
    }

    #[test]
    fn test_flat_banks_multiple_banks() {
        let mut banks = FlatBanks::default();
        banks.push(&[1, 2]);
        banks.push(&[3, 4, 5, 6]);
        banks.push(&[7, 8]);

        assert_eq!(banks.flat, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(banks.starts, vec![1, 3, 7]);
        assert_eq!(banks.ends, vec![2, 6, 8]);
        assert_eq!(pg_slice(&banks, 0), &[1, 2]);
        assert_eq!(pg_slice(&banks, 1), &[3, 4, 5, 6]);
        assert_eq!(pg_slice(&banks, 2), &[7, 8]);
    }

    #[test]
    fn test_flat_banks_empty_first_and_middle_banks() {
        let mut banks = FlatBanks::default();
        banks.push(&[]);
        banks.push(&[1, 2]);
        banks.push(&[]);
        banks.push(&[3, 4]);

        assert_eq!(banks.flat, vec![1, 2, 3, 4]);
        assert_eq!(banks.starts, vec![1, 1, 3, 3]);
        assert_eq!(banks.ends, vec![0, 2, 2, 4]);
        assert!(pg_slice(&banks, 0).is_empty());
        assert_eq!(pg_slice(&banks, 1), &[1, 2]);
        assert!(pg_slice(&banks, 2).is_empty());
        assert_eq!(pg_slice(&banks, 3), &[3, 4]);
    }
}
