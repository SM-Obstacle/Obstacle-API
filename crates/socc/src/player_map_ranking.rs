use std::collections::HashMap;

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use deadpool_redis::redis;
use entity::{
    global_records, map_ranking_score, map_ranking_score_history, player_ranking_score,
    player_ranking_score_history, ranking_period,
};
use player_map_ranking::compute_scores;
use records_lib::{
    RedisPool,
    redis_key::{map_ranking, player_ranking},
    sync,
};
use sea_orm::{
    ActiveValue::Set,
    ColumnTrait as _, ConnectionTrait, DbErr, DeriveIden, DynIden, EntityTrait, QueryFilter as _,
    QueryOrder as _, QuerySelect as _, TransactionTrait,
    sea_query::{Expr, ExprTrait as _, IntoIden, OnConflict, Query},
};

use crate::scheduler::{Job, JobContext};

const CHUNK_SIZE: usize = 1000;

/// The columns shared by the ranking score tables of the players and the maps.
#[derive(DeriveIden)]
enum ScoreColumn {
    IsGlobal,
    PeriodId,
    Score,
}

/// The tables holding the ranking scores of one kind of item (players or maps).
struct ScoreTables {
    /// The latest score of each item, like `player_ranking_score`.
    current: DynIden,
    /// The scores that changed at each period, like `player_ranking_score_history`.
    history: DynIden,
    /// The column referencing the item in both tables, like `player_id`.
    id: DynIden,
}

fn player_tables() -> ScoreTables {
    ScoreTables {
        current: player_ranking_score::Entity.into_iden(),
        history: player_ranking_score_history::Entity.into_iden(),
        id: player_ranking_score::Column::PlayerId.into_iden(),
    }
}

fn map_tables() -> ScoreTables {
    ScoreTables {
        current: map_ranking_score::Entity.into_iden(),
        history: map_ranking_score_history::Entity.into_iden(),
        id: map_ranking_score::Column::MapId.into_iden(),
    }
}

/// Returns the current scores of the items, for the global ranking or the periodic one.
///
/// The items with a score of 0 aren't stored, so they're absent from the returned map.
async fn get_current_scores<C: ConnectionTrait>(
    conn: &C,
    tables: &ScoreTables,
    is_global: bool,
) -> Result<HashMap<u32, f64>, DbErr> {
    let stmt = Query::select()
        .column(tables.id.clone())
        .column(ScoreColumn::Score)
        .from(tables.current.clone())
        .and_where(Expr::col(ScoreColumn::IsGlobal).eq(is_global))
        .take();

    conn.query_all(&stmt)
        .await?
        .into_iter()
        .map(|row| Ok((row.try_get_by_index(0)?, row.try_get_by_index(1)?)))
        .collect()
}

/// Saves the new scores of the items, for the global ranking or the periodic one.
///
/// Only the scores that changed are written: they're added to the history at the given period,
/// and the current scores are updated. The scores of 0 are removed from the current scores, and
/// the items missing from `scores` are considered to have a score of 0.
///
/// Returns the amount of scores that changed.
async fn save_scores<C: ConnectionTrait>(
    conn: &C,
    tables: &ScoreTables,
    period_id: i32,
    is_global: bool,
    scores: impl IntoIterator<Item = (u32, f64)>,
) -> Result<usize, DbErr> {
    let mut current_scores = get_current_scores(conn, tables, is_global).await?;

    let mut changes = scores
        .into_iter()
        .collect::<HashMap<_, _>>()
        .into_iter()
        .filter(|(id, score)| current_scores.remove(id).unwrap_or(0.) != *score)
        .collect::<Vec<_>>();
    // The items left weren't given a score this time, so they drop to 0.
    changes.extend(current_scores.into_keys().map(|id| (id, 0.)));
    changes.sort_unstable_by_key(|(id, _)| *id);

    for chunk in changes.chunks(CHUNK_SIZE) {
        let mut stmt = Query::insert()
            .into_table(tables.history.clone())
            .columns([
                ScoreColumn::PeriodId.into_iden(),
                tables.id.clone(),
                ScoreColumn::Score.into_iden(),
            ])
            .take();
        for (id, score) in chunk {
            stmt.values_panic([period_id.into(), (*id).into(), (*score).into()]);
        }
        conn.execute(&stmt).await?;
    }

    let (dropped, updated): (Vec<_>, Vec<_>) =
        changes.iter().copied().partition(|(_, score)| *score == 0.);

    for chunk in updated.chunks(CHUNK_SIZE) {
        let mut stmt = Query::insert()
            .into_table(tables.current.clone())
            .columns([
                ScoreColumn::IsGlobal.into_iden(),
                tables.id.clone(),
                ScoreColumn::Score.into_iden(),
            ])
            .on_conflict(
                OnConflict::columns([ScoreColumn::IsGlobal.into_iden(), tables.id.clone()])
                    .update_column(ScoreColumn::Score)
                    .to_owned(),
            )
            .take();
        for (id, score) in chunk {
            stmt.values_panic([is_global.into(), (*id).into(), (*score).into()]);
        }
        conn.execute(&stmt).await?;
    }

    for chunk in dropped.chunks(CHUNK_SIZE) {
        let stmt = Query::delete()
            .from_table(tables.current.clone())
            .and_where(Expr::col(ScoreColumn::IsGlobal).eq(is_global))
            .and_where(Expr::col(tables.id.clone()).is_in(chunk.iter().map(|(id, _)| *id)))
            .take();
        conn.execute(&stmt).await?;
    }

    Ok(changes.len())
}

/// Returns the scores of the players and maps of the last global ranking, if any.
async fn get_last_global_scores<C: ConnectionTrait>(
    conn: &C,
) -> Result<Option<(HashMap<u32, f64>, HashMap<u32, f64>)>, DbErr> {
    let has_global_period = ranking_period::Entity::find()
        .filter(ranking_period::Column::IsGlobal.eq(true))
        .one(conn)
        .await?
        .is_some();
    if !has_global_period {
        return Ok(None);
    }

    Ok(Some((
        get_current_scores(conn, &player_tables(), true).await?,
        get_current_scores(conn, &map_tables(), true).await?,
    )))
}

/// Combines the scores of a periodic ranking with the global scores, in tiers.
///
/// The players/maps that were active during the period (having a periodic score above 0) are
/// ranked first, by their periodic score. The other ones are ranked below, by their global score.
///
/// To keep a single sortable score (for both Redis and the DB), the active ones get their
/// periodic score offset by the highest global score, plus one.
fn tier_scores<K>(
    scores: impl IntoIterator<Item = (K, f64)>,
    id: impl Fn(&K) -> u32,
    global_scores: &HashMap<u32, f64>,
) -> Vec<(K, f64)> {
    let offset = global_scores.values().copied().fold(0., f64::max) + 1.;

    scores
        .into_iter()
        .map(|(key, score)| {
            let score = if score > 0. {
                score + offset
            } else {
                global_scores.get(&id(&key)).copied().unwrap_or(0.)
            };
            (key, score)
        })
        .collect()
}

/// Computes and saves the player/map ranking scores.
///
/// If `from` is `None`, the scores are computed from all the records, and saved as a global
/// ranking period. These scores aren't saved to Redis.
///
/// Otherwise, the scores are computed from the records made since `from`, then combined with the
/// last global scores (see [`tier_scores`]), and saved both to the DB and to Redis.
async fn do_update<C: ConnectionTrait + TransactionTrait>(
    conn: &C,
    redis_pool: &RedisPool,
    from: Option<DateTime<Utc>>,
) -> anyhow::Result<()> {
    let is_global = from.is_none();

    let scores = compute_scores(conn, from)
        .await
        .context("couldn't compute the scores")?;

    let (player_scores, map_scores) = if is_global {
        (
            scores.player_scores.into_iter().collect::<Vec<_>>(),
            scores.map_scores.into_iter().collect::<Vec<_>>(),
        )
    } else {
        let (global_player_scores, global_map_scores) = get_last_global_scores(conn)
            .await
            .context("couldn't get the last global scores")?
            .unwrap_or_else(|| {
                tracing::warn!(
                    "No global ranking period found, inactive players and maps will have a score of 0"
                );
                Default::default()
            });

        (
            tier_scores(
                scores.player_scores,
                |player| player.inner.id,
                &global_player_scores,
            ),
            tier_scores(scores.map_scores, |map| map.inner.id, &global_map_scores),
        )
    };

    let redis_pipe = if is_global {
        None
    } else {
        let mut pipe = redis::pipe();
        pipe.atomic();
        for (player, score) in &player_scores {
            pipe.zadd(player_ranking(), player.inner.id, *score);
        }
        for (map, score) in &map_scores {
            pipe.zadd(map_ranking(), map.inner.id, *score);
        }
        Some(pipe)
    };

    let (player_changes, map_changes) = sync::transaction(conn, async |txn| {
        let new_period = ranking_period::ActiveModel {
            period_date: Set(chrono::Utc::now().naive_utc()),
            is_global: Set(is_global),
            ..Default::default()
        };
        let new_period_id = ranking_period::Entity::insert(new_period)
            .exec(txn)
            .await?
            .last_insert_id;

        let player_changes = save_scores(
            txn,
            &player_tables(),
            new_period_id,
            is_global,
            player_scores
                .iter()
                .map(|(player, score)| (player.inner.id, *score)),
        )
        .await?;
        let map_changes = save_scores(
            txn,
            &map_tables(),
            new_period_id,
            is_global,
            map_scores.iter().map(|(map, score)| (map.inner.id, *score)),
        )
        .await?;

        Ok::<_, DbErr>((player_changes, map_changes))
    })
    .await?;

    tracing::info!("{player_changes} player scores and {map_changes} map scores changed");

    if let Some(pipe) = redis_pipe {
        let mut redis_conn = redis_pool
            .get()
            .await
            .context("couldn't get redis connection")?;
        pipe.exec_async(&mut redis_conn)
            .await
            .context("couldn't save scores to Redis")?;
    }

    Ok(())
}

/// Computes the global (all-time) player/map ranking scores.
///
/// It must be registered in the same scheduler group as [`PeriodicRanking`], and before it: the
/// periodic ranking reads the global scores written by this one, so they must not overlap, and the
/// periodic one must use fresh global scores when both are due at the same time.
pub struct GlobalRanking;

impl Job for GlobalRanking {
    fn name(&self) -> &'static str {
        "global_ranking"
    }

    async fn run(&self, ctx: JobContext<'_>) -> anyhow::Result<()> {
        do_update(&ctx.db.sql_conn, &ctx.db.redis_pool, None).await
    }
}

/// Returns the date of the most recent record, if any.
///
/// This is the same set of records as the one the scores are computed from. The query reads the
/// records by descending date and stops at the first one, instead of a `MAX` that would scan all of
/// them.
async fn last_record_date<C: ConnectionTrait>(conn: &C) -> Result<Option<DateTime<Utc>>, DbErr> {
    let date = global_records::Entity::find()
        .select_only()
        .column(global_records::Column::RecordDate)
        .order_by_desc(global_records::Column::RecordDate)
        .limit(1)
        .into_tuple::<chrono::NaiveDateTime>()
        .one(conn)
        .await?;
    Ok(date.map(|date| date.and_utc()))
}

/// Computes the player/map ranking scores from the records made during the period preceding the
/// most recent record. The period is the duration between the last two occurrences of the job's
/// schedule.
///
/// Anchoring the period on the last record rather than on the run time keeps the ranking
/// meaningful when no record was made recently.
///
/// See [`GlobalRanking`] for the registration constraints.
pub struct PeriodicRanking;

impl Job for PeriodicRanking {
    fn name(&self) -> &'static str {
        "periodic_ranking"
    }

    async fn run(&self, ctx: JobContext<'_>) -> anyhow::Result<()> {
        let period = ctx
            .period
            .context("the schedule of the periodic ranking has no previous period")?;
        let last_record_date = last_record_date(&ctx.db.sql_conn)
            .await
            .context("couldn't get the date of the last record")?;
        let Some(last_record_date) = last_record_date else {
            tracing::warn!("There is no record, skipping the periodic ranking");
            return Ok(());
        };

        do_update(
            &ctx.db.sql_conn,
            &ctx.db.redis_pool,
            Some(last_record_date - period),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use entity::{maps, players};

    use super::*;

    async fn current_map_scores<C: ConnectionTrait>(
        conn: &C,
        is_global: bool,
    ) -> anyhow::Result<Vec<(u32, f64)>> {
        let mut scores = get_current_scores(conn, &map_tables(), is_global)
            .await?
            .into_iter()
            .collect::<Vec<_>>();
        scores.sort_unstable_by_key(|(id, _)| *id);
        Ok(scores)
    }

    async fn map_history<C: ConnectionTrait>(conn: &C) -> anyhow::Result<Vec<(i32, u32, f64)>> {
        Ok(map_ranking_score_history::Entity::find()
            .order_by_asc(map_ranking_score_history::Column::PeriodId)
            .order_by_asc(map_ranking_score_history::Column::MapId)
            .all(conn)
            .await?
            .into_iter()
            .map(|row| (row.period_id, row.map_id, row.score))
            .collect())
    }

    #[tokio::test]
    async fn save_only_changed_scores() -> anyhow::Result<()> {
        test_env::wrap(async |db| {
            let conn = &db.sql_conn;

            players::Entity::insert(players::ActiveModel {
                id: Set(1),
                login: Set("login".to_owned()),
                name: Set("name".to_owned()),
                role: Set(0),
                ..Default::default()
            })
            .exec(conn)
            .await?;
            maps::Entity::insert_many((1..=4).map(|id| maps::ActiveModel {
                id: Set(id),
                game_id: Set(format!("map_{id}")),
                name: Set(format!("map_{id}")),
                player_id: Set(1),
                ..Default::default()
            }))
            .exec(conn)
            .await?;
            ranking_period::Entity::insert_many([1, 2, 3, 4].map(|period_id| {
                ranking_period::ActiveModel {
                    period_id: Set(period_id),
                    period_date: Set(chrono::DateTime::from_timestamp(period_id as i64 * 3600, 0)
                        .unwrap()
                        .naive_utc()),
                    is_global: Set(period_id == 4),
                }
            }))
            .exec(conn)
            .await?;

            // The scores of 0 aren't stored.
            let changes = save_scores(
                conn,
                &map_tables(),
                1,
                false,
                [(1, 10.), (2, 5.), (3, 0.), (4, 0.)],
            )
            .await?;
            assert_eq!(changes, 2);
            assert_eq!(current_map_scores(conn, false).await?, [(1, 10.), (2, 5.)]);

            // Only the changed scores are saved. Map 4 is missing, so it keeps its score of 0.
            let changes =
                save_scores(conn, &map_tables(), 2, false, [(1, 10.), (2, 7.), (3, 3.)]).await?;
            assert_eq!(changes, 2);
            assert_eq!(
                current_map_scores(conn, false).await?,
                [(1, 10.), (2, 7.), (3, 3.)]
            );

            // Map 1 drops to 0 by being missing, so it's removed from the current scores.
            let changes =
                save_scores(conn, &map_tables(), 3, false, [(2, 7.), (3, 3.), (4, 0.)]).await?;
            assert_eq!(changes, 1);
            assert_eq!(current_map_scores(conn, false).await?, [(2, 7.), (3, 3.)]);

            // The global scores are separate from the periodic ones.
            let changes = save_scores(conn, &map_tables(), 4, true, [(1, 100.)]).await?;
            assert_eq!(changes, 1);
            assert_eq!(current_map_scores(conn, true).await?, [(1, 100.)]);
            assert_eq!(current_map_scores(conn, false).await?, [(2, 7.), (3, 3.)]);

            assert_eq!(
                map_history(conn).await?,
                [
                    (1, 1, 10.),
                    (1, 2, 5.),
                    (2, 2, 7.),
                    (2, 3, 3.),
                    (3, 1, 0.),
                    (4, 1, 100.),
                ]
            );

            anyhow::Ok(())
        })
        .await
    }
}
