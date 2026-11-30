//! Roles and the permissions they grant.
//!
//! The server checks permissions, never roles: a route says what it needs to do, and the role of
//! the user says whether they may. Adding a role, or moving a permission from one role to another,
//! is then a change in [`Role::permissions`] alone.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

/// What a user may do on the administration server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Read the events, their editions and their maps.
    ReadEvents,
    /// Create and change events and their editions, with immediate effect on the API.
    ManageEvents,
    /// Create, change and remove the users of the administration server.
    ManageUsers,
}

/// The role of a user, which decides their permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Can do everything.
    Admin,
    /// Can look at the events.
    ///
    /// This is the role of the people who will submit their own events: the submission and its
    /// approval by an admin aren't implemented yet.
    Organizer,
}

impl Role {
    /// Every role, in decreasing order of privilege.
    pub const ALL: [Self; 2] = [Self::Admin, Self::Organizer];

    /// The permissions granted by this role.
    pub fn permissions(self) -> &'static [Permission] {
        match self {
            Self::Admin => &[
                Permission::ReadEvents,
                Permission::ManageEvents,
                Permission::ManageUsers,
            ],
            Self::Organizer => &[Permission::ReadEvents],
        }
    }

    /// Whether this role grants the provided permission.
    pub fn has(self, permission: Permission) -> bool {
        self.permissions().contains(&permission)
    }

    /// The name of the role, as it is stored and written on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Organizer => "organizer",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error returned when parsing an unknown role.
#[derive(Debug, thiserror::Error)]
#[error("unknown role `{0}`, expected one of: admin, organizer")]
pub struct UnknownRole(pub String);

impl FromStr for Role {
    type Err = UnknownRole;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|role| role.as_str() == s)
            .ok_or_else(|| UnknownRole(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_round_trip_through_their_name() {
        for role in Role::ALL {
            assert_eq!(role.as_str().parse::<Role>().unwrap(), role);
        }
        assert!("root".parse::<Role>().is_err());
    }

    #[test]
    fn only_admins_manage() {
        assert!(Role::Admin.has(Permission::ManageEvents));
        assert!(Role::Admin.has(Permission::ManageUsers));
        assert!(Role::Organizer.has(Permission::ReadEvents));
        assert!(!Role::Organizer.has(Permission::ManageEvents));
        assert!(!Role::Organizer.has(Permission::ManageUsers));
    }
}
