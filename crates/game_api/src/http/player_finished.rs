use crate::{ApiErrorKind, RecordsResult, RecordsResultExt};
use actix_web::web::Json;
use chrono::{DateTime, Utc};
use entity::{checkpoint_times, event_edition_records, maps, records, types};
use records_lib::{
    NullableInteger, RedisPool,
    opt_event::OptEvent,
    ranks,
    records_notifier::{NewRecordEvent, NewRecordMap, NewRecordPlayer, RecordsNotifier},
    sync,
};
use sea_orm::{
    ActiveValue::Set, ColumnTrait as _, ConnectionTrait, EntityTrait, ExprTrait as _,
    QueryFilter as _, QueryOrder, QuerySelect, QueryTrait, TransactionTrait,
};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Debug, Clone)]
#[cfg_attr(test, derive(Serialize))]
pub struct InsertRecordParams {
    pub time: i32,
    pub respawn_count: i32,
    pub flags: Option<u32>,
    pub cps: Vec<i32>,
}

#[derive(Deserialize, Debug)]
#[cfg_attr(test, derive(Serialize))]
pub struct HasFinishedBody {
    pub map_uid: String,
    #[serde(flatten)]
    pub rest: InsertRecordParams,
}

pub type PlayerFinishedBody = Json<HasFinishedBody>;

#[derive(Serialize)]
pub struct HasFinishedResponse {
    has_improved: bool,
    old: i32,
    new: i32,
    current_rank: i32,
    old_rank: NullableInteger,
}

struct SendQueryParam<'a> {
    body: &'a InsertRecordParams,
    event_record_id: Option<u32>,
    at: chrono::NaiveDateTime,
    mode_version: Option<types::ModeVersion>,
    event: OptEvent<'a>,
}

async fn send_query<C: ConnectionTrait>(
    conn: &C,
    player_id: u32,
    map_id: u32,
    SendQueryParam {
        body,
        event_record_id,
        at,
        mode_version,
        event,
    }: SendQueryParam<'_>,
) -> Result<u32, sea_orm::DbErr> {
    let new_record = records::ActiveModel {
        record_player_id: Set(player_id),
        map_id: Set(map_id),
        time: Set(body.time),
        respawn_count: Set(body.respawn_count),
        record_date: Set(at),
        flags: body.flags.map(Set).unwrap_or_default(),
        event_record_id: Set(event_record_id),
        modeversion: Set(mode_version),
        ..Default::default()
    };

    let record_id = records::Entity::insert(new_record)
        .exec(conn)
        .await?
        .last_insert_id;

    checkpoint_times::Entity::insert_many(body.cps.iter().enumerate().map(|(idx, time)| {
        checkpoint_times::ActiveModel {
            cp_num: Set(idx as _),
            map_id: Set(map_id),
            record_id: Set(record_id),
            time: Set(*time),
        }
    }))
    .exec(conn)
    .await?;

    if let Some((ev, ed)) = event.get() {
        let new_event_record = event_edition_records::ActiveModel {
            record_id: Set(record_id),
            event_id: Set(ev.id),
            edition_id: Set(ed.id),
        };
        event_edition_records::Entity::insert(new_event_record)
            .exec(conn)
            .await?;
    }

    Ok(record_id)
}

#[derive(Clone, Copy)]
pub struct ExpandedInsertRecordParams<'a> {
    pub body: &'a InsertRecordParams,
    pub at: DateTime<Utc>,
    pub event: OptEvent<'a>,
    pub mode_version: Option<types::ModeVersion>,
}

pub(super) async fn insert_record<C>(
    conn: &C,
    params: ExpandedInsertRecordParams<'_>,
    map_id: u32,
    player_id: u32,
    event_record_id: Option<u32>,
) -> RecordsResult<u32>
where
    C: ConnectionTrait,
{
    let record_id = send_query(
        conn,
        player_id,
        map_id,
        SendQueryParam {
            body: params.body,
            event_record_id,
            at: params.at.naive_utc(),
            mode_version: params.mode_version,
            event: params.event,
        },
    )
    .await
    .with_api_err()?;

    Ok(record_id)
}

pub struct FinishedOutput {
    pub record_id: u32,
    pub player_id: u32,
    pub res: HasFinishedResponse,
}

async fn get_old_record<C: ConnectionTrait>(
    conn: &C,
    player_id: u32,
    map_id: u32,
    event: OptEvent<'_>,
) -> RecordsResult<Option<records::Model>> {
    records::Entity::find()
        .filter(
            records::Column::MapId
                .eq(map_id)
                .and(records::Column::RecordPlayerId.eq(player_id)),
        )
        .order_by_asc(records::Column::Time)
        .limit(1)
        .apply_if(event.get(), |q, (ev, ed)| {
            q.reverse_join(event_edition_records::Entity).filter(
                event_edition_records::Column::EventId
                    .eq(ev.id)
                    .and(event_edition_records::Column::EditionId.eq(ed.id)),
            )
        })
        .one(conn)
        .await
        .with_api_err()
}

async fn lock_map_records<C: ConnectionTrait>(conn: &C, map_id: u32) -> RecordsResult<()> {
    // TODO(#105): once sea-query supports "LOCK IN SHARE MODE" syntax for MySQL/MariaDB,
    // use a shared lock instead of an exclusive one.
    // See https://github.com/SeaQL/sea-query/pull/980
    let _ = records::Entity::find()
        .select_only()
        .expr(1)
        .filter(records::Column::MapId.eq(map_id))
        .lock_exclusive()
        .into_tuple::<(i32,)>()
        .all(conn)
        .await
        .with_api_err()?;
    Ok(())
}

struct RecordSaveOutput {
    old_record: Option<records::Model>,
    record_id: u32,
}

pub async fn finished<C>(
    conn: &C,
    redis_pool: &RedisPool,
    params: ExpandedInsertRecordParams<'_>,
    player_login: &str,
    map: &maps::Model,
    records_notifier: &RecordsNotifier,
) -> RecordsResult<FinishedOutput>
where
    C: ConnectionTrait + TransactionTrait,
{
    // First, we retrieve all what we need to save the record
    let player = records_lib::must::have_player(conn, player_login)
        .await
        .with_api_err()?;
    let player_id = player.id;

    // Return an error if the player was banned at the time.
    if let Some(ban) = super::player::get_ban_during(conn, player_id, params.at).await? {
        return Err(ApiErrorKind::BannedPlayer(ban));
    }

    // We check that the cps times are coherent to the final time
    if matches!(map.cps_number, Some(num) if num + 1 != params.body.cps.len() as u32)
        || params.body.cps.iter().sum::<i32>() != params.body.time
    {
        return Err(ApiErrorKind::InvalidTimes);
    }

    let result = sync::transaction(conn, async |txn| {
        // Lock the rows related to the map
        lock_map_records(txn, map.id).await?;

        let old_record = get_old_record(txn, player_id, map.id, params.event).await?;
        let new_record_id = insert_record(txn, params, map.id, player_id, None).await?;

        RecordsResult::Ok(RecordSaveOutput {
            old_record,
            record_id: new_record_id,
        })
    })
    .await?;

    let new = params.body.time;
    let old_time = result.old_record.map(|record| record.time);
    let has_improved = old_time.is_none_or(|old| new < old);
    let old = old_time.unwrap_or(new);

    // The SQL transaction is committed, so the leaderboard gets rebuilt from the database, with
    // the new record in it, before the ranks are read.
    //
    // This rebuild runs SQL queries while holding a Redis connection, so it runs in a transaction
    // of its own: the SQL connection is taken before the Redis one. A request must never wait for
    // a connection of one pool while it holds one of the other, or under load the requests that
    // hold every Redis connection wait on those that hold every SQL connection, and the other way
    // round, until the pools time out.
    let ranks = sync::transaction_with_config(
        conn,
        None,
        Some(sea_orm::AccessMode::ReadOnly),
        async |txn| {
            let mut redis_conn = redis_pool.get().await.with_api_err()?;
            ranks::get_ranks(
                txn,
                &mut redis_conn,
                [(map.id, old), (map.id, new)],
                params.event,
            )
            .await
            .with_api_err()
        },
    )
    .await?;

    let old_rank = old_time.is_some().then(|| {
        ranks[0]
            - if has_improved {
                // On an improvement, the player's own new time is faster than their old one
                // and counted ahead of it: leave them out, so that the old rank is the one
                // they had among the others before.
                1
            } else {
                0
            }
    });

    let current_rank = if has_improved {
        let new_rank = ranks[1];

        records_notifier.notify_new_record(NewRecordEvent {
            record_id: result.record_id,
            map: NewRecordMap {
                map_uid: map.game_id.clone(),
                name: map.name.clone(),
            },
            player: NewRecordPlayer {
                login: player.login,
                name: player.name,
            },
            rank: new_rank,
            record_date: params.at,
            time: new,
        });

        new_rank
    } else {
        // Their best time is still the old one.
        ranks[0]
    };

    Ok(FinishedOutput {
        record_id: result.record_id,
        player_id,
        res: HasFinishedResponse {
            has_improved,
            old,
            new,
            current_rank,
            old_rank: old_rank.into(),
        },
    })
}
