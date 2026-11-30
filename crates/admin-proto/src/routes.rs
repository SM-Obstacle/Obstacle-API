//! The routes of the administration server.
//!
//! Every route but `GET /health` and the two login routes requires a session: the
//! `Authorization: Bearer <token>` header of a [`LoginResponse`](crate::auth::LoginResponse).
//! Every error is an [`ApiError`](crate::ApiError) body.
//!
//! | Route | Permission | Body | Response |
//! |---|---|---|---|
//! | `GET /health` | | | `"ok"` |
//! | `POST /auth/challenge` | | [`ChallengeRequest`](crate::auth::ChallengeRequest) | [`ChallengeResponse`](crate::auth::ChallengeResponse) |
//! | `POST /auth/login` | | [`LoginRequest`](crate::auth::LoginRequest) | [`LoginResponse`](crate::auth::LoginResponse) |
//! | `POST /auth/logout` | | | 204 |
//! | `GET /auth/me` | | | [`Me`](crate::auth::Me) |
//! | `POST /operations/{id}/cancel` | | | [`CancelOutcome`](crate::operation::CancelOutcome) |
//! | `GET /users` | `manage_users` | | `Vec<`[`User`](crate::users::User)`>` |
//! | `POST /users` | `manage_users` | [`CreateUser`](crate::users::CreateUser) | [`User`](crate::users::User) |
//! | `GET /events` | `read_events` | | `Vec<`[`Event`](crate::events::Event)`>` |
//! | `GET /events/{handle}` | `read_events` | | [`Event`](crate::events::Event) |
//! | `POST /events` | `manage_events` | [`CreateEvent`](crate::events::CreateEvent) | [`Event`](crate::events::Event) |
//! | `POST /events/{handle}/editions` | `manage_events` | [`CreateEdition`](crate::events::CreateEdition) | [`Edition`](crate::events::Edition) |
//! | `GET /events/{handle}/editions/{id}/maps` | `read_events` | | `Vec<`[`EditionMap`](crate::maps::EditionMap)`>` |
//! | `PUT /events/{handle}/editions/{id}/maps` | `manage_events` | [`SetEditionMaps`](crate::maps::SetEditionMaps) | [`EditionMapsChanged`](crate::maps::EditionMapsChanged) |
//! | `POST /events/{handle}/editions/{id}/maps/import-mx` | `manage_events` | [`ImportMxMappack`](crate::maps::ImportMxMappack) | [`EditionMapsChanged`](crate::maps::EditionMapsChanged) |
//! | `DELETE /events/{handle}/editions/{id}/maps` | `manage_events` | | [`EditionMapsChanged`](crate::maps::EditionMapsChanged) |
//! | `GET /maps/search?q=&limit=` | `read_events` | | `Vec<`[`MapSearchResult`](crate::maps::MapSearchResult)`>` |
//!
//! The routes which change something are operations: see [`crate::operation`].
