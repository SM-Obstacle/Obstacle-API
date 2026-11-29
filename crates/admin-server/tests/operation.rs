//! The operations happen entirely, or not at all.

use std::sync::Arc;

use admin_proto::{events::CreateEvent, operation::CancelOutcome};
use admin_server::{
    AppState,
    error::{ServerError, ServerResult},
    service,
};
use deadpool_redis::redis::AsyncCommands as _;
use entity::event;
use sea_orm::{EntityTrait as _, PaginatorTrait as _};
use tokio::sync::Notify;

mod common;
use common::*;

fn live_key() -> String {
    format!("v3:test-admin-op:{}", records_lib::gen_random_str(12))
}

async fn members(state: &AppState, key: &str) -> anyhow::Result<Vec<String>> {
    let mut redis = state.api_db.redis_pool.get().await?;
    let mut members: Vec<String> = redis.smembers(key).await?;
    members.sort();
    Ok(members)
}

async fn event_count(state: &AppState) -> anyhow::Result<u64> {
    Ok(event::Entity::find().count(&state.api_db.sql_conn).await?)
}

fn create_event(handle: &str) -> CreateEvent {
    CreateEvent {
        handle: handle.into(),
        cooldown: None,
    }
}

async fn seed_key(state: &AppState, key: &str) -> anyhow::Result<()> {
    let mut redis = state.api_db.redis_pool.get().await?;
    let _: () = redis.sadd(key, &["old"]).await?;
    let _: () = redis.expire(key, 600).await?;
    Ok(())
}

#[tokio::test]
async fn a_committed_operation_changes_both_databases() -> anyhow::Result<()> {
    with_state(async |state| {
        let key = live_key();
        seed_key(&state, &key).await?;

        let op = state.operations.start_with_id(1, "op".into()).unwrap();
        op.atomic(&state.api_db, async |tx| {
            service::events::create(tx.sql(), create_event("ok")).await?;
            tx.stage_set_replace(&key, &["new".to_owned()]).await
        })
        .await
        .unwrap();

        assert_eq!(event_count(&state).await?, 1);
        assert_eq!(members(&state, &key).await?, ["new"]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_failed_operation_changes_nothing() -> anyhow::Result<()> {
    with_state(async |state| {
        let key = live_key();
        seed_key(&state, &key).await?;

        let op = state.operations.start_with_id(1, "op".into()).unwrap();
        let result: ServerResult<()> = op
            .atomic(&state.api_db, async |tx| {
                service::events::create(tx.sql(), create_event("failed")).await?;
                tx.stage_set_replace(&key, &["new".to_owned()]).await?;
                tx.stage_delete("v3:test-admin-op:other").await?;
                Err(ServerError::bad_request("something is wrong"))
            })
            .await;

        assert!(result.is_err());
        assert_eq!(event_count(&state).await?, 0);
        assert_eq!(members(&state, &key).await?, ["old"]);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_cancelled_operation_changes_nothing() -> anyhow::Result<()> {
    with_state(async |state| {
        let key = live_key();
        seed_key(&state, &key).await?;

        let started = Arc::new(Notify::new());
        let op = state.operations.start_with_id(1, "op".into()).unwrap();

        let body = op.atomic(&state.api_db, async |tx| {
            service::events::create(tx.sql(), create_event("cancelled")).await?;
            tx.stage_set_replace(&key, &["new".to_owned()]).await?;
            started.notify_one();
            // Wait for the cancellation, which never lets this finish.
            futures::future::pending::<()>().await;
            Ok(())
        });
        let cancel = async {
            started.notified().await;
            // Another user can't cancel it.
            assert_eq!(state.operations.cancel(2, "op"), CancelOutcome::NotFound);
            assert_eq!(state.operations.cancel(1, "op"), CancelOutcome::Cancelled);
        };
        let (result, ()) = tokio::join!(body, cancel);

        let error = result.unwrap_err();
        assert_eq!(error.code(), admin_proto::ErrorCode::Cancelled);
        assert_eq!(event_count(&state).await?, 0);
        assert_eq!(members(&state, &key).await?, ["old"]);

        // The operation is gone once finished.
        drop(op);
        assert_eq!(state.operations.cancel(1, "op"), CancelOutcome::NotFound);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn operation_ids_are_unique_per_user() -> anyhow::Result<()> {
    with_state(async |state| {
        let _first = state.operations.start_with_id(1, "op".into()).unwrap();
        assert!(state.operations.start_with_id(1, "op".into()).is_err());
        let _other_user = state.operations.start_with_id(2, "op".into()).unwrap();
        Ok(())
    })
    .await
}

#[tokio::test]
async fn an_operation_can_be_cancelled_during_its_grace() -> anyhow::Result<()> {
    with_state(async |state| {
        let op = state.operations.start_with_id(1, "op".into()).unwrap();
        // Long enough to fail the test if the cancellation doesn't stop it.
        let grace = op.grace(std::time::Duration::from_secs(60));
        let cancel = async {
            tokio::task::yield_now().await;
            assert_eq!(state.operations.cancel(1, "op"), CancelOutcome::Cancelled);
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(grace, cancel)
        })
        .await?;
        assert_eq!(
            result.unwrap_err().code(),
            admin_proto::ErrorCode::Cancelled
        );
        Ok(())
    })
    .await
}
