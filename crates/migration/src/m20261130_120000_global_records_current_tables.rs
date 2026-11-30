//! Replaces the `global_records` and `global_event_records` views with "current" tables, holding
//! the personal best of each player on each map, globally and per event edition.
//!
//! `records` stays the history: every finish of a player is still saved there, PB or not. The
//! current tables are derived from it, and kept in sync by triggers, so that every writer -- the
//! game API, the `admin` crate, the test suite and manual SQL alike -- updates them without having
//! to know they exist. They can always be rebuilt from `records` with the procedures below.
//!
//! The rules are the ones of the old views:
//!
//! * The personal best of a player on a map is their record with the lowest time. When several
//!   records share that time, the most recent one (the highest `record_id`) is kept.
//! * `global_records` holds the personal bests of every map, except the event versions of an
//!   original map, in an edition with `non_original_maps = 0` (like the `_benchmark` maps of the
//!   Benchmark 2). Their records are already saved on the original maps, so they would only be
//!   duplicates. The maps of the events without original maps (Winter, Summer, ...) are ordinary
//!   maps and keep their personal bests.
//! * `global_event_records` holds the personal bests among the records attached to each event
//!   edition through `event_edition_records`.
//!
//! The old views excluded each record attached to an edition with `non_original_maps = 0`, rather
//! than whole maps. On the production data, both rules give exactly the same rows.

use sea_orm_migration::prelude::*;

use crate::m20250806_191954_create_views::view_creation;

/// The columns copied from `records` into both current tables.
const COLS: &str = "record_id, record_player_id, map_id, time, respawn_count, record_date, \
                    flags, try_count, event_record_id, modeversion";

/// Whether the map `{map}` is the event version of an original map, so its records stay out of
/// `global_records`.
fn excluded_map(map: &str) -> String {
    format!(
        "exists (select 1 from event_edition_maps xm \
            inner join event_edition xe on xe.event_id = xm.event_id and xe.id = xm.edition_id \
            where xm.map_id = {map} and xm.original_map_id is not null \
                and xm.original_map_id <> xm.map_id and xe.non_original_maps = 0)"
    )
}

/// Inserts into `global_records` the personal bests among the records `r` matching `filter`.
///
/// The rows of the matched (map, player) pairs must have been deleted first.
fn insert_global_best(filter: &str) -> String {
    let excluded = excluded_map("g.map_id");
    format!(
        "insert into global_records ({COLS}) \
        select g.record_id, g.record_player_id, g.map_id, g.time, g.respawn_count, \
            g.record_date, g.flags, g.try_count, g.event_record_id, g.modeversion \
        from ( \
            select max(b.record_id) as record_id \
            from records b \
            inner join ( \
                select r.map_id, r.record_player_id, min(r.time) as time \
                from records r \
                where {filter} \
                group by r.map_id, r.record_player_id \
            ) p on p.map_id = b.map_id and p.record_player_id = b.record_player_id \
                and p.time = b.time \
            group by b.map_id, b.record_player_id \
        ) best \
        inner join records g on g.record_id = best.record_id \
        where not {excluded}"
    )
}

/// Inserts into `global_event_records` the personal bests per edition among the records `r`
/// matching `filter`.
///
/// The rows of the matched (edition, map, player) tuples must have been deleted first.
fn insert_global_event_best(filter: &str) -> String {
    format!(
        "insert into global_event_records ({COLS}, event_id, edition_id) \
        select g.record_id, g.record_player_id, g.map_id, g.time, g.respawn_count, \
            g.record_date, g.flags, g.try_count, g.event_record_id, g.modeversion, \
            ge.event_id, ge.edition_id \
        from ( \
            select max(b.record_id) as record_id \
            from records b \
            inner join event_edition_records be on be.record_id = b.record_id \
            inner join ( \
                select e.event_id, e.edition_id, r.map_id, r.record_player_id, \
                    min(r.time) as time \
                from records r \
                inner join event_edition_records e on e.record_id = r.record_id \
                where {filter} \
                group by e.event_id, e.edition_id, r.map_id, r.record_player_id \
            ) p on p.event_id = be.event_id and p.edition_id = be.edition_id \
                and p.map_id = b.map_id and p.record_player_id = b.record_player_id \
                and p.time = b.time \
            group by p.event_id, p.edition_id, p.map_id, p.record_player_id \
        ) best \
        inner join records g on g.record_id = best.record_id \
        inner join event_edition_records ge on ge.record_id = g.record_id"
    )
}

/// The filter on `records r` matching the records of a player on a map.
const PAIR_FILTER: &str = "r.map_id = p_map_id and r.record_player_id = p_player_id";

/// The filter on `records r` matching the records of the maps of the edition of the row `new`
/// of `event_edition`.
const EDITION_MAPS_FILTER: &str = "r.map_id in (select m.map_id from event_edition_maps m \
                                   where m.event_id = new.event_id and m.edition_id = new.id)";

fn procedures() -> [(&'static str, String); 3] {
    [
        (
            "refresh_player_global_records",
            format!(
                "create procedure refresh_player_global_records( \
                    in p_map_id int unsigned, in p_player_id int unsigned) \
                modifies sql data \
                begin \
                    delete from global_records \
                    where map_id = p_map_id and record_player_id = p_player_id; \
                    {}; \
                end",
                insert_global_best(PAIR_FILTER)
            ),
        ),
        (
            "refresh_map_global_records",
            format!(
                "create procedure refresh_map_global_records(in p_map_id int unsigned) \
                modifies sql data \
                begin \
                    delete from global_records where map_id = p_map_id; \
                    {}; \
                end",
                insert_global_best("r.map_id = p_map_id")
            ),
        ),
        (
            "refresh_player_global_event_records",
            format!(
                "create procedure refresh_player_global_event_records( \
                    in p_map_id int unsigned, in p_player_id int unsigned) \
                modifies sql data \
                begin \
                    delete from global_event_records \
                    where map_id = p_map_id and record_player_id = p_player_id; \
                    {}; \
                end",
                insert_global_event_best(PAIR_FILTER)
            ),
        ),
    ]
}

/// Calls `refresh_player_global_event_records` for the player and map of the record `{id}`.
fn refresh_event_pair_of_record(id: &str) -> String {
    format!(
        "set v_map_id = null; \
        set v_player_id = null; \
        select map_id, record_player_id into v_map_id, v_player_id \
            from records where record_id = {id}; \
        if v_map_id is not null then \
            call refresh_player_global_event_records(v_map_id, v_player_id); \
        end if;"
    )
}

fn triggers() -> [(&'static str, String); 9] {
    let excluded_new = excluded_map("new.map_id");

    [
        // A new record replaces the current PB of the player if it is at least as fast. On equal
        // times, the most recent record wins.
        (
            "records_global_records_after_insert",
            format!(
                "create trigger records_global_records_after_insert \
                after insert on records for each row \
                begin \
                    if not {excluded_new} then \
                        delete from global_records \
                        where map_id = new.map_id and record_player_id = new.record_player_id \
                            and (time > new.time \
                                or (time = new.time and record_id < new.record_id)); \
                        insert into global_records ({COLS}) \
                        select new.record_id, new.record_player_id, new.map_id, new.time, \
                            new.respawn_count, new.record_date, new.flags, new.try_count, \
                            new.event_record_id, new.modeversion \
                        from dual \
                        where not exists (select 1 from global_records g \
                            where g.map_id = new.map_id \
                                and g.record_player_id = new.record_player_id); \
                    end if; \
                end"
            ),
        ),
        // Edited records (like a corrected time) are rare: the PBs of the pairs are rebuilt.
        (
            "records_global_records_after_update",
            "create trigger records_global_records_after_update \
            after update on records for each row \
            begin \
                call refresh_player_global_records(old.map_id, old.record_player_id); \
                call refresh_player_global_event_records(old.map_id, old.record_player_id); \
                if new.map_id <> old.map_id or new.record_player_id <> old.record_player_id then \
                    call refresh_player_global_records(new.map_id, new.record_player_id); \
                    call refresh_player_global_event_records(new.map_id, new.record_player_id); \
                end if; \
            end"
            .to_owned(),
        ),
        // The rows of a deleted record go away by the foreign keys, then the previous best
        // record of the player, if any, takes over.
        (
            "records_global_records_after_delete",
            "create trigger records_global_records_after_delete \
            after delete on records for each row \
            begin \
                call refresh_player_global_records(old.map_id, old.record_player_id); \
                call refresh_player_global_event_records(old.map_id, old.record_player_id); \
            end"
            .to_owned(),
        ),
        // A record is attached to an edition after its insertion in `records`, so the event PBs
        // are updated from here.
        (
            "event_edition_records_global_after_insert",
            format!(
                "create trigger event_edition_records_global_after_insert \
                after insert on event_edition_records for each row \
                begin \
                    delete g from global_event_records g \
                    inner join records r on r.record_id = new.record_id \
                    where g.event_id = new.event_id and g.edition_id = new.edition_id \
                        and g.map_id = r.map_id and g.record_player_id = r.record_player_id \
                        and (g.time > r.time or (g.time = r.time and g.record_id < r.record_id)); \
                    insert into global_event_records ({COLS}, event_id, edition_id) \
                    select r.record_id, r.record_player_id, r.map_id, r.time, r.respawn_count, \
                        r.record_date, r.flags, r.try_count, r.event_record_id, r.modeversion, \
                        new.event_id, new.edition_id \
                    from records r \
                    where r.record_id = new.record_id \
                        and not exists (select 1 from global_event_records g \
                            where g.event_id = new.event_id and g.edition_id = new.edition_id \
                                and g.map_id = r.map_id \
                                and g.record_player_id = r.record_player_id); \
                end"
            ),
        ),
        (
            "event_edition_records_global_after_update",
            format!(
                "create trigger event_edition_records_global_after_update \
                after update on event_edition_records for each row \
                begin \
                    declare v_map_id int unsigned; \
                    declare v_player_id int unsigned; \
                    {} \
                    {} \
                end",
                refresh_event_pair_of_record("old.record_id"),
                refresh_event_pair_of_record("new.record_id"),
            ),
        ),
        (
            "event_edition_records_global_after_delete",
            format!(
                "create trigger event_edition_records_global_after_delete \
                after delete on event_edition_records for each row \
                begin \
                    declare v_map_id int unsigned; \
                    declare v_player_id int unsigned; \
                    {} \
                end",
                refresh_event_pair_of_record("old.record_id"),
            ),
        ),
        // Adding a map to an edition, or removing it, can exclude it from `global_records` or
        // bring it back.
        (
            "event_edition_maps_global_records_after_insert",
            "create trigger event_edition_maps_global_records_after_insert \
            after insert on event_edition_maps for each row \
            call refresh_map_global_records(new.map_id)"
                .to_owned(),
        ),
        (
            "event_edition_maps_global_records_after_update",
            "create trigger event_edition_maps_global_records_after_update \
            after update on event_edition_maps for each row \
            begin \
                if not (new.map_id <=> old.map_id) \
                    or not (new.original_map_id <=> old.original_map_id) \
                    or new.event_id <> old.event_id or new.edition_id <> old.edition_id then \
                    call refresh_map_global_records(old.map_id); \
                    if new.map_id <> old.map_id then \
                        call refresh_map_global_records(new.map_id); \
                    end if; \
                end if; \
            end"
            .to_owned(),
        ),
        (
            "event_edition_maps_global_records_after_delete",
            "create trigger event_edition_maps_global_records_after_delete \
            after delete on event_edition_maps for each row \
            call refresh_map_global_records(old.map_id)"
                .to_owned(),
        ),
    ]
}

/// The trigger on `event_edition`, kept apart because it rebuilds every map of the edition at
/// once, which no procedure covers.
fn edition_trigger() -> String {
    format!(
        "create trigger event_edition_global_records_after_update \
        after update on event_edition for each row \
        begin \
            if new.non_original_maps <> old.non_original_maps then \
                delete from global_records where map_id in (select m.map_id \
                    from event_edition_maps m \
                    where m.event_id = new.event_id and m.edition_id = new.id); \
                {}; \
            end if; \
        end",
        insert_global_best(EDITION_MAPS_FILTER)
    )
}

const EDITION_TRIGGER: &str = "event_edition_global_records_after_update";

const CREATE_GLOBAL_RECORDS: &str = "create table global_records ( \
        record_id int(10) unsigned not null, \
        record_player_id int(11) unsigned not null, \
        map_id int(11) unsigned not null, \
        time int(11) not null, \
        respawn_count int(11) not null, \
        record_date datetime not null, \
        flags int(11) unsigned not null default 0, \
        try_count int(11) unsigned default null, \
        event_record_id int(10) unsigned default null, \
        modeversion varchar(11) default null, \
        primary key (map_id, record_player_id), \
        unique key uk_global_records_record (record_id), \
        key idx_global_records_on_map_time (map_id, time, record_date, record_id), \
        key idx_global_records_on_map_date (map_id, record_date, record_id), \
        key idx_global_records_on_player_date (record_player_id, record_date, record_id), \
        key idx_global_records_on_date (record_date, record_id), \
        constraint fk_global_records_record foreign key (record_id) \
            references records (record_id) on delete cascade \
    )";

const CREATE_GLOBAL_EVENT_RECORDS: &str = "create table global_event_records ( \
        record_id int(10) unsigned not null, \
        record_player_id int(11) unsigned not null, \
        map_id int(11) unsigned not null, \
        time int(11) not null, \
        respawn_count int(11) not null, \
        record_date datetime not null, \
        flags int(11) unsigned not null default 0, \
        try_count int(11) unsigned default null, \
        event_record_id int(10) unsigned default null, \
        modeversion varchar(11) default null, \
        event_id int(11) unsigned not null, \
        edition_id int(11) unsigned not null, \
        primary key (event_id, edition_id, map_id, record_player_id), \
        unique key uk_global_event_records_record (record_id), \
        key idx_global_event_records_on_map_time \
            (event_id, edition_id, map_id, time, record_date, record_id), \
        key idx_global_event_records_on_map_date \
            (event_id, edition_id, map_id, record_date, record_id), \
        key idx_global_event_records_on_player (record_player_id, map_id), \
        constraint fk_global_event_records_record foreign key (record_id) \
            references event_edition_records (record_id) on delete cascade, \
        constraint fk_global_event_records_edition foreign key (event_id, edition_id) \
            references event_edition (event_id, id) on update cascade \
    )";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        db.execute_unprepared("drop view global_event_records")
            .await?;
        db.execute_unprepared("drop view global_records").await?;

        db.execute_unprepared(CREATE_GLOBAL_RECORDS).await?;
        db.execute_unprepared(CREATE_GLOBAL_EVENT_RECORDS).await?;

        // The tables are filled before the triggers exist, so the API must not save records
        // while this runs.
        db.execute_unprepared(&insert_global_best("true")).await?;
        db.execute_unprepared(&insert_global_event_best("true"))
            .await?;

        for (_, procedure) in procedures() {
            db.execute_unprepared(&procedure).await?;
        }
        for (_, trigger) in triggers() {
            db.execute_unprepared(&trigger).await?;
        }
        db.execute_unprepared(&edition_trigger()).await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        db.execute_unprepared(&format!("drop trigger {EDITION_TRIGGER}"))
            .await?;
        for (name, _) in triggers() {
            db.execute_unprepared(&format!("drop trigger {name}"))
                .await?;
        }
        for (name, _) in procedures() {
            db.execute_unprepared(&format!("drop procedure {name}"))
                .await?;
        }

        db.execute_unprepared("drop table global_event_records")
            .await?;
        db.execute_unprepared("drop table global_records").await?;

        db.execute_unprepared(view_creation::CREATE_VIEW_GLOBAL_RECORDS)
            .await?;
        db.execute_unprepared(view_creation::CREATE_VIEW_GLOBAL_EVENT_RECORDS)
            .await?;

        Ok(())
    }
}
