//! Runtime principals and access control for entries and volumes.
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::store::{Error, Id, Result};

/// An account identity, independent of its devices and transport connections.
/// A deserialized principal is a claim; authentication must verify its account kind.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub enum Principal {
    Human(Id),
    Service(Id),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub enum Permission {
    Read,
    Write,
    Append,
    ManagePermissions,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", content = "principal", rename_all = "snake_case")]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub enum Subject {
    Public,
    Principal(Principal),
    SessionParticipants,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub struct Grant {
    pub subject: Subject,
    pub permissions: Vec<Permission>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub struct Acl {
    pub grants: Vec<Grant>,
}

impl Acl {
    // fuzz: store_contract
    pub fn validate(&self) -> Result<()> {
        let mut subjects = BTreeSet::new();
        for grant in &self.grants {
            if !subjects.insert(&grant.subject) || grant.permissions.is_empty() {
                return Err(Error::InvalidInput(
                    "ACL grants require distinct subjects and permissions",
                ));
            }
            let mut permissions = BTreeSet::new();
            for permission in &grant.permissions {
                if !permissions.insert(*permission) {
                    return Err(Error::InvalidInput("ACL permissions cannot be repeated"));
                }
                if grant.subject == Subject::Public && *permission == Permission::ManagePermissions
                {
                    return Err(Error::InvalidInput("public grants cannot manage permissions"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn checked(&self) -> Result<CheckedAcl<'_>> {
        self.validate()?;
        Ok(CheckedAcl(self))
    }
    pub fn permits(&self, principal: Option<Principal>, permission: Permission) -> bool {
        self.checked().is_ok_and(|acl| acl.permits(principal, permission))
    }
}
pub(crate) struct CheckedAcl<'a>(&'a Acl);
impl CheckedAcl<'_> {
    pub(crate) fn permits(&self, principal: Option<Principal>, permission: Permission) -> bool {
        self.permits_in_session(principal, false, permission)
    }

    pub(crate) fn permits_in_session(
        &self,
        principal: Option<Principal>,
        participant: bool,
        permission: Permission,
    ) -> bool {
        if principal.is_none() && permission != Permission::Read {
            return false;
        }
        self.0.grants.iter().any(|grant| {
            let matches = match grant.subject {
                Subject::Public => true,
                Subject::SessionParticipants => participant,
                Subject::Principal(subject) => Some(subject) == principal,
            };
            matches && grant.permissions.contains(&permission)
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "acl", rename_all = "snake_case")]
#[cfg_attr(feature = "app-host", derive(rkyv::Archive, rkyv::Serialize, rkyv::Deserialize))]
pub enum EntryAcl {
    #[default]
    Inherit,
    Replace(Acl),
}

impl EntryAcl {
    pub fn effective<'a>(&'a self, volume_acl: &'a Acl) -> &'a Acl {
        match self {
            Self::Inherit => volume_acl,
            Self::Replace(acl) => acl,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert successful fixture operations.")]
mod tests {
    use super::*;

    fn id(byte: u8) -> Id {
        Id::from_bytes([byte; 16])
    }

    #[test]
    fn replacement_permissions_do_not_inherit_public_or_owner() {
        let anne = Principal::Human(id(1));
        let bob = Principal::Human(id(2));
        let volume = Acl {
            grants: vec![
                Grant { subject: Subject::Public, permissions: vec![Permission::Read] },
                Grant {
                    subject: Subject::Principal(anne),
                    permissions: vec![Permission::Read, Permission::Write],
                },
            ],
        };
        let replacement = EntryAcl::Replace(Acl {
            grants: vec![Grant {
                subject: Subject::Principal(bob),
                permissions: vec![Permission::Read],
            }],
        });
        assert!(EntryAcl::Inherit.effective(&volume).permits(None, Permission::Read));
        let acl = replacement.effective(&volume);
        assert!(acl.permits(Some(bob), Permission::Read));
        assert!(!acl.permits(None, Permission::Read));
        assert!(!acl.permits(Some(anne), Permission::Read));
        assert!(!acl.permits(Some(bob), Permission::Write));
    }

    #[test]
    fn malformed_acls_fail_closed_and_public_writes_require_identity() {
        let public_write = Grant { subject: Subject::Public, permissions: vec![Permission::Write] };
        let acl = Acl { grants: vec![public_write.clone()] };
        assert!(acl.validate().is_ok());
        assert!(acl.permits(Some(Principal::Human(id(1))), Permission::Write));
        assert!(!acl.permits(None, Permission::Write));
        for grants in [
            vec![public_write.clone(), public_write],
            vec![Grant { subject: Subject::Public, permissions: vec![] }],
            vec![Grant {
                subject: Subject::Public,
                permissions: vec![Permission::Read, Permission::Read],
            }],
            vec![Grant {
                subject: Subject::Public,
                permissions: vec![Permission::Read, Permission::ManagePermissions],
            }],
        ] {
            let invalid = Acl { grants };
            assert!(invalid.validate().is_err());
            assert!(!invalid.permits(None, Permission::Read));
        }
        assert!(Acl::default().validate().is_ok());
        assert!(!Acl::default().permits(Some(Principal::Human(id(1))), Permission::Read));
    }
}
