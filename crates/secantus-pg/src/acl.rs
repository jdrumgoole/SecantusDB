//! An object's access control list as PostgreSQL 15 keeps and changes it
//! (acl.c): an ordered list of aclitems, each a grantee's privileges and
//! grant options FROM ONE GRANTOR. `aclupdate` changes one grantee's item
//! from one grantor in place (appending it when there is none, removing it
//! when it holds nothing), refuses a grant option given back up the chain
//! that gave it (`check_circularity`), and when a grantee loses a grant
//! option takes back what it granted with it (`recursive_revoke`: 2BP01
//! without CASCADE). `merge_acl_with_grant` (aclchk.c) applies a GRANT or
//! REVOKE to every grantee through it, as one grantor.
//!
//! The stores (`__sql_grants__`, `__sql_column_grants__`,
//! `__sql_object_acl__`) record an item's grantor only when it is not the
//! object's owner: an item granted by the owner follows the owner, as
//! `aclnewowner` makes it do on PostgreSQL.

use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};

/// One aclitem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AclItem {
    pub(crate) grantee: String,
    pub(crate) grantor: String,
    pub(crate) privs: Vec<&'static str>,
    pub(crate) goptions: Vec<&'static str>,
}

/// `has_privs_of_role(member, role)`, as the caller decides it.
pub(crate) type HasPrivs<'a> = &'a dyn Fn(&str, &str) -> bool;

fn is_public(role: &str) -> bool {
    role.eq_ignore_ascii_case("PUBLIC")
}

fn union(a: &mut Vec<&'static str>, b: &[&'static str]) {
    for p in b {
        if !a.contains(p) {
            a.push(p);
        }
    }
}

/// `aclmask(acl, roleid, ownerId, mask, how)` for grant options: of
/// `wanted`, those `role` holds grant options for -- every one when it has
/// the owner's privileges, else through an item granted to it, to PUBLIC,
/// or to a role whose privileges it has. `all` is ACLMASK_ALL (stop once
/// every one is found); the answer is the same either way.
pub(crate) fn options_held(
    acl: &[AclItem],
    role: &str,
    owner: &str,
    wanted: &[&'static str],
    has_privs: HasPrivs<'_>,
) -> Vec<&'static str> {
    if wanted.is_empty() {
        return Vec::new();
    }
    if has_privs(role, owner) {
        return wanted.to_vec();
    }
    let mut out = Vec::new();
    for item in acl {
        if is_public(&item.grantee) || item.grantee == role || has_privs(role, &item.grantee) {
            for p in wanted {
                if item.goptions.contains(p) && !out.contains(p) {
                    out.push(*p);
                }
            }
        }
    }
    out
}

/// `aclmask_direct`: the grant options of `wanted` granted to `role` itself
/// (every one for the owner), not through PUBLIC or a role it is in.
pub(crate) fn options_held_directly(
    acl: &[AclItem],
    role: &str,
    owner: &str,
    wanted: &[&'static str],
) -> Vec<&'static str> {
    if role == owner {
        return wanted.to_vec();
    }
    wanted
        .iter()
        .copied()
        .filter(|p| {
            acl.iter()
                .any(|i| i.grantee == role && i.goptions.contains(p))
        })
        .collect()
}

/// `check_circularity`: granting `goptions` to `grantee` as `grantor` must
/// not hand a grant option back to a role the grantor holds it through.
fn check_circularity(
    acl: &[AclItem],
    grantee: &str,
    grantor: &str,
    privs: &[&'static str],
    goptions: &[&'static str],
    owner: &str,
    has_privs: HasPrivs<'_>,
) -> PgWireResult<()> {
    if grantor == owner {
        return Ok(());
    }
    // Zap every grant option of the grantee, and what depends on it.
    let mut work = acl.to_vec();
    while let Some(i) = work
        .iter()
        .position(|i| i.grantee == grantee && !i.goptions.is_empty())
    {
        let item = work[i].clone();
        let all: Vec<&'static str> = {
            let mut v = item.privs.clone();
            union(&mut v, &item.goptions);
            v
        };
        aclupdate(
            &mut work,
            &item.grantee,
            &item.grantor,
            &all,
            &item.goptions,
            false,
            owner,
            true,
            has_privs,
        )?;
    }
    // The grantor's independently derived grant options.
    let own = options_held(&work, grantor, owner, privs, has_privs);
    if goptions.iter().any(|p| !own.contains(p)) {
        return Err(PgWireError::UserError(Box::new(ErrorInfo::new(
            "ERROR".into(),
            "0LP01".into(), // invalid_grant_operation
            "grant options cannot be granted back to your own grantor".into(),
        ))));
    }
    Ok(())
}

/// `aclupdate(old_acl, mod_aip, modechg, ownerId, behavior)`: add (`add`)
/// or remove `privs` and `goptions` on `grantee`'s item from `grantor`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn aclupdate(
    acl: &mut Vec<AclItem>,
    grantee: &str,
    grantor: &str,
    privs: &[&'static str],
    goptions: &[&'static str],
    add: bool,
    owner: &str,
    cascade: bool,
    has_privs: HasPrivs<'_>,
) -> PgWireResult<()> {
    if add && !goptions.is_empty() {
        check_circularity(acl, grantee, grantor, privs, goptions, owner, has_privs)?;
    }
    let at = match acl
        .iter()
        .position(|i| i.grantee == grantee && i.grantor == grantor)
    {
        Some(at) => at,
        None => {
            acl.push(AclItem {
                grantee: grantee.to_string(),
                grantor: grantor.to_string(),
                privs: Vec::new(),
                goptions: Vec::new(),
            });
            acl.len() - 1
        }
    };
    let old_goptions = acl[at].goptions.clone();
    {
        let item = &mut acl[at];
        if add {
            union(&mut item.privs, privs);
            union(&mut item.goptions, goptions);
        } else {
            item.privs.retain(|p| !privs.contains(p));
            item.goptions.retain(|p| !goptions.contains(p));
        }
    }
    let new_goptions = acl[at].goptions.clone();
    // An item holding nothing is no item.
    if acl[at].privs.is_empty() && acl[at].goptions.is_empty() {
        acl.remove(at);
    }
    let lost: Vec<&'static str> = old_goptions
        .iter()
        .copied()
        .filter(|p| !new_goptions.contains(p))
        .collect();
    if !lost.is_empty() && !is_public(grantee) {
        recursive_revoke(acl, grantee, &lost, owner, cascade, has_privs)?;
    }
    Ok(())
}

/// `recursive_revoke`: `grantee` lost the grant options `revoke`; what it
/// granted with them -- and it holds them no longer through another
/// grantor -- goes too, with CASCADE, and is 2BP01 without.
fn recursive_revoke(
    acl: &mut Vec<AclItem>,
    grantee: &str,
    revoke: &[&'static str],
    owner: &str,
    cascade: bool,
    has_privs: HasPrivs<'_>,
) -> PgWireResult<()> {
    if grantee == owner {
        return Ok(());
    }
    let still = options_held(acl, grantee, owner, revoke, has_privs);
    let revoke: Vec<&'static str> = revoke
        .iter()
        .copied()
        .filter(|p| !still.contains(p))
        .collect();
    if revoke.is_empty() {
        return Ok(());
    }
    while let Some(i) = acl
        .iter()
        .position(|i| i.grantor == grantee && i.privs.iter().any(|p| revoke.contains(p)))
    {
        if !cascade {
            let mut info = ErrorInfo::new(
                "ERROR".into(),
                "2BP01".into(), // dependent_objects_still_exist
                "dependent privileges exist".into(),
            );
            info.hint = Some("Use CASCADE to revoke them too.".into());
            return Err(PgWireError::UserError(Box::new(info)));
        }
        let dependent = acl[i].grantee.clone();
        aclupdate(
            acl, &dependent, grantee, &revoke, &revoke, false, owner, cascade, has_privs,
        )?;
    }
    Ok(())
}

/// `merge_acl_with_grant`: a GRANT (`is_grant`) or REVOKE of `privileges`,
/// as `grantor`, for each of `grantees`. With `grant_option` a GRANT gives
/// the grant options too, and a REVOKE (GRANT OPTION FOR) takes only them;
/// a plain REVOKE takes both.
#[allow(clippy::too_many_arguments)]
pub(crate) fn merge_acl_with_grant(
    acl: &mut Vec<AclItem>,
    is_grant: bool,
    grant_option: bool,
    cascade: bool,
    grantees: &[String],
    privileges: &[&'static str],
    grantor: &str,
    owner: &str,
    has_privs: HasPrivs<'_>,
) -> PgWireResult<()> {
    if privileges.is_empty() {
        return Ok(());
    }
    for grantee in grantees {
        if is_grant && grant_option && is_public(grantee) {
            return Err(PgWireError::UserError(Box::new(ErrorInfo::new(
                "ERROR".into(),
                "0LP01".into(),
                "grant options can only be granted to roles".into(),
            ))));
        }
        let privs: &[&'static str] = if is_grant || !grant_option {
            privileges
        } else {
            &[]
        };
        let goptions: &[&'static str] = if !is_grant || grant_option {
            privileges
        } else {
            &[]
        };
        aclupdate(
            acl, grantee, grantor, privs, goptions, is_grant, owner, cascade, has_privs,
        )?;
    }
    Ok(())
}

/// `privs` in the order of `order` (ACL_ALL_RIGHTS_STR's for the kind).
pub(crate) fn ordered(privs: &[&'static str], order: &[&'static str]) -> Vec<&'static str> {
    order
        .iter()
        .copied()
        .filter(|p| privs.contains(p))
        .collect()
}

/// A privilege name as one of `order`'s `'static` names.
pub(crate) fn intern(name: &str, order: &[&'static str]) -> Option<&'static str> {
    order.iter().copied().find(|p| *p == name)
}
