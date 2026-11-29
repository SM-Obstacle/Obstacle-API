//! The maps of the API.

use admin_proto::maps::MapSearchResult;
use entity::{maps, players};
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, EntityTrait as _, ExprTrait as _, QueryFilter as _,
    QueryOrder as _, QuerySelect as _, RelationTrait as _, sea_query::JoinType,
};

use crate::error::{ServerError, ServerResult};

/// The maximum number of maps a search returns.
pub const MAX_SEARCH_LIMIT: u32 = 100;

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Searches the maps whose unstyled name contains the query, or whose UID is the query.
pub async fn search<C: ConnectionTrait>(
    conn: &C,
    query: &str,
    limit: Option<u32>,
) -> ServerResult<Vec<MapSearchResult>> {
    let query = query.trim();
    if query.is_empty() {
        return Err(ServerError::bad_request("the search query is empty"));
    }
    let limit = limit.unwrap_or(20).clamp(1, MAX_SEARCH_LIMIT);

    let rows: Vec<(String, String, String, Option<i32>)> = maps::Entity::find()
        .select_only()
        .column(maps::Column::GameId)
        .column(maps::Column::Name)
        .column(players::Column::Login)
        .column(maps::Column::MxId)
        .join(JoinType::InnerJoin, maps::Relation::Players.def())
        .filter(
            maps::Column::UnstyledName
                .like(format!("%{}%", escape_like(query)))
                .or(maps::Column::GameId.eq(query)),
        )
        .order_by_asc(maps::Column::UnstyledName)
        .limit(u64::from(limit))
        .into_tuple()
        .all(conn)
        .await?;

    Ok(rows
        .into_iter()
        .map(|(uid, name, author_login, mx_id)| MapSearchResult {
            uid,
            name,
            author_login,
            mx_id,
        })
        .collect())
}
