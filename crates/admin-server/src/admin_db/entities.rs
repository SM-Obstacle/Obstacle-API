//! The tables of the administration database.

/// The users of the administration server.
pub mod user {
    use sea_orm::entity::prelude::*;

    /// A user.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "admin_user")]
    pub struct Model {
        /// The ID of the user.
        #[sea_orm(primary_key)]
        pub id: u32,
        /// The name of the user, which they log in with.
        #[sea_orm(unique)]
        pub name: String,
        /// The role of the user, see [`admin_proto::Role`].
        pub role: String,
        /// When the user was created.
        pub created_at: DateTimeUtc,
    }

    /// The relations of a user.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        /// The keys of the user.
        #[sea_orm(has_many = "super::user_key::Entity")]
        Keys,
        /// The sessions of the user.
        #[sea_orm(has_many = "super::session::Entity")]
        Sessions,
    }

    impl Related<super::user_key::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::Keys.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// The public keys the users log in with.
pub mod user_key {
    use sea_orm::entity::prelude::*;

    /// A public key of a user.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "admin_user_key")]
    pub struct Model {
        /// The ID of the key.
        #[sea_orm(primary_key)]
        pub id: u32,
        /// The user the key belongs to.
        pub user_id: u32,
        /// The base64 Ed25519 public key.
        #[sea_orm(unique)]
        pub public_key: String,
        /// When the key was added.
        pub created_at: DateTimeUtc,
    }

    /// The relations of a key.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        /// The user of the key.
        #[sea_orm(
            belongs_to = "super::user::Entity",
            from = "Column::UserId",
            to = "super::user::Column::Id",
            on_delete = "Cascade"
        )]
        User,
    }

    impl Related<super::user::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::User.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}

/// The open sessions.
pub mod session {
    use sea_orm::entity::prelude::*;

    /// A session.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "admin_session")]
    pub struct Model {
        /// The SHA-256 of the token, in hex: the token itself is never stored.
        #[sea_orm(primary_key, auto_increment = false)]
        pub token_hash: String,
        /// The user of the session.
        pub user_id: u32,
        /// When the session was opened.
        pub created_at: DateTimeUtc,
        /// When the session expires.
        pub expires_at: DateTimeUtc,
    }

    /// The relations of a session.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {
        /// The user of the session.
        #[sea_orm(
            belongs_to = "super::user::Entity",
            from = "Column::UserId",
            to = "super::user::Column::Id",
            on_delete = "Cascade"
        )]
        User,
    }

    impl Related<super::user::Entity> for Entity {
        fn to() -> RelationDef {
            Relation::User.def()
        }
    }

    impl ActiveModelBehavior for ActiveModel {}
}
