//! Users and roles (`routers/users.py`).
//!
//! Every page and every change here is a command of whoever is logged in:
//! `usersInfo`, `rolesInfo`, `createUser`, `updateUser`, `dropUser`,
//! `createRole`, `updateRole`, `dropRole`. The console adds no privilege:
//! a user who may not manage users is shown the server's refusal. The
//! server is the authority on which roles exist and on what a role or a
//! user document may be; nothing is checked here that the server checks.
//!
//! **Passwords.** A password arrives in a form's body and goes to the
//! server in the one command that needs it. It is never put in an address,
//! a log line, a page or a re-rendered form, and it is not in the query
//! history, which these pages do not write. The request's body and the
//! form's values are blanked by [`crate::App`] and the listener when the
//! request is answered, and the command's copy here when the server has
//! answered. A message of the server's is searched for the password
//! before it is shown or logged (`scrubbed`): the server should never put
//! one there, and this does not rely on that.
//!
//! Names (a user's, a role's, a database's) are text wherever they are
//! shown: a value of a template, a `data-` attribute, or one encoded path
//! segment, never part of a script expression or an element's id.

use zeroize::Zeroizing;

use super::ops::database_of;
use super::writes::{field, into_modal, see_other, write_refusal};
use super::*;
use crate::render::encode_segment;

/// What replaces a password found in a message.
const REDACTED: &str = "<redacted>";

/// `text` without `secrets`.
fn scrubbed(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        if out.contains(secret) {
            out = out.replace(secret, REDACTED);
        }
    }
    out
}

/// `write_refusal`, with `secrets` taken out of whatever it says.
fn refusal_without(error: ClientError, secrets: &[&str]) -> Result<(u16, String), PageError> {
    match write_refusal(error) {
        Ok((status, message)) => Ok((status, scrubbed(&message, secrets))),
        Err(error) => Err(PageError {
            status: error.status,
            summary: scrubbed(&error.summary, secrets),
            detail: error.detail.map(|detail| scrubbed(&detail, secrets)),
        }),
    }
}

/// A role as a user or a role is granted it: `role@db`.
fn binding_text(binding: &Bson) -> String {
    match binding {
        Bson::Document(binding) => format!(
            "{}@{}",
            binding.get_str("role").unwrap_or_default(),
            binding.get_str("db").unwrap_or_default()
        ),
        Bson::String(role) => role.clone(),
        other => other.to_string(),
    }
}

fn bindings(doc: &Document, field: &str) -> Vec<String> {
    doc.get_array(field)
        .map(|roles| roles.iter().map(binding_text).collect())
        .unwrap_or_default()
}

/// What a role's checkbox carries: the role and its database, as JSON, so
/// that any name comes back as it was.
fn binding_value(role: &str, db: &str) -> String {
    json!({"role": role, "db": db}).to_string()
}

/// A JSON array typed into a form, as Extended JSON; nothing typed is an
/// empty array.
fn json_array(raw: &str, what: &str) -> Result<Vec<Bson>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value =
        serde_json::from_str(raw).map_err(|e| format!("{what} is not valid JSON: {e}"))?;
    if !value.is_array() {
        return Err(format!("{what} must be a JSON array."));
    }
    match Bson::try_from(value) {
        Ok(Bson::Array(items)) => Ok(items),
        Ok(_) => Err(format!("{what} must be a JSON array.")),
        Err(e) => Err(format!("{what} is not valid Extended JSON: {e}")),
    }
}

/// The roles a form asks for: each ticked box (`roles`, a role and its
/// database) and whatever the `more_roles` field names, an array as the
/// server takes it. Each once, in the form's order.
fn roles_of(form: &[(String, String)]) -> Result<Vec<Bson>, String> {
    let mut roles: Vec<Bson> = Vec::new();
    for (_, value) in form.iter().filter(|(name, _)| name == "roles") {
        let ticked: Value = serde_json::from_str(value)
            .map_err(|_| "A role in the form could not be read.".to_string())?;
        match (ticked["role"].as_str(), ticked["db"].as_str()) {
            (Some(role), Some(db)) => {
                roles.push(Bson::Document(bson::doc! {"role": role, "db": db}))
            }
            _ => return Err("A role in the form could not be read.".to_string()),
        }
    }
    roles.extend(json_array(field(form, "more_roles"), "More roles")?);
    let mut once: Vec<Bson> = Vec::new();
    for role in roles {
        if !once.contains(&role) {
            once.push(role);
        }
    }
    Ok(once)
}

fn pretty_array(items: &[Bson]) -> Result<String, PageError> {
    serde_json::to_string_pretty(&Bson::Array(items.to_vec()).into_relaxed_extjson())
        .map_err(|e| PageError::internal(format!("an array could not be shown as JSON: {e}")))
}

fn array_of(doc: &Document, field: &str) -> Vec<Bson> {
    doc.get_array(field).cloned().unwrap_or_default()
}

/// A role as the roles page lists it.
fn role_row(role: &Document) -> Value {
    let privileges: Vec<Value> = array_of(role, "privileges")
        .iter()
        .filter_map(Bson::as_document)
        .map(|privilege| {
            let resource = privilege
                .get("resource")
                .cloned()
                .unwrap_or(Bson::Null)
                .into_relaxed_extjson()
                .to_string();
            let actions: Vec<String> = array_of(privilege, "actions")
                .iter()
                .map(|action| match action {
                    Bson::String(action) => action.clone(),
                    other => other.to_string(),
                })
                .collect();
            json!({"resource": resource, "actions": actions})
        })
        .collect();
    json!({
        "name": role.get_str("role").unwrap_or_default(),
        "db": role.get_str("db").unwrap_or_default(),
        "builtin": matches!(role.get("isBuiltin"), Some(Bson::Boolean(true))),
        "privileges": privileges,
        "inherits": bindings(role, "roles"),
    })
}

fn done(db: &str, page: &str, notice: &str) -> Response {
    see_other(&format!(
        "/{page}?db={}&notice={}",
        encode_segment(db),
        encode_segment(notice)
    ))
}

/// The listing again, by a script's request: htmx sends the browser to
/// its address. Not a reload of the page the browser is on (`HX-Refresh`):
/// that page may be the reply to a create form that was refused, and
/// reloading it would post that form, its password included, again.
fn reload(page: &str, db: &str) -> Response {
    Response::html(200, String::new())
        .with_header("HX-Redirect", &format!("/{page}?db={}", encode_segment(db)))
}

impl Pages {
    /// The user a request drops (`DELETE /users/{db}/{user}`): its
    /// database and name. For [`crate::App`], which ends the session of a
    /// user who dropped themselves.
    pub fn user_dropped_by(request: &Request) -> Option<(String, String)> {
        if request.method != "DELETE" {
            return None;
        }
        match segments(&request.path)?.as_slice() {
            [users, db, user] if users == "users" => Some((db.clone(), user.clone())),
            _ => None,
        }
    }

    /// The names of the roles of `db`, sorted; or why they could not be
    /// listed.
    fn role_names(&self, visit: &Visit, db: &str) -> Result<Vec<String>, String> {
        match client::list_roles(visit.conn, db, false) {
            Ok(roles) => {
                let mut names: Vec<String> = roles
                    .iter()
                    .filter_map(|role| role.get_str("role").ok().map(str::to_string))
                    .collect();
                names.sort();
                names.dedup();
                Ok(names)
            }
            Err(e) => {
                log::warn!(
                    "admin console: the roles of {db:?} could not be listed: {:?}",
                    e.to_string()
                );
                Err(e.to_string())
            }
        }
    }

    // ---- users ------------------------------------------------------------

    /// The users page, with whatever a request left to say on it. `form`
    /// is what was typed into a create form that was refused: the name and
    /// the roles are shown again, the password never.
    fn users_rendered(
        &self,
        visit: &Visit,
        db: &str,
        refused: Option<(u16, Vec<String>)>,
        notice: Option<&str>,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let (mut status, users, mut errors) = match client::list_users(visit.conn, db) {
            Ok(users) => (200, users, Vec::new()),
            Err(e) => {
                let (status, message) = refusal(e)?;
                log::warn!("admin console: usersInfo on {db:?} was refused: {message:?}");
                (status, Vec::new(), vec![message])
            }
        };
        if let Some((refused, messages)) = refused {
            status = refused;
            errors.splice(0..0, messages);
        }
        let users: Vec<Value> = users
            .iter()
            .map(|user| {
                json!({
                    "name": user.get_str("user").unwrap_or_default(),
                    "roles": bindings(user, "roles"),
                })
            })
            .collect();
        let ticked: Vec<&str> = form
            .iter()
            .filter(|(name, _)| name == "roles")
            .map(|(_, value)| value.as_str())
            .collect();
        let (roles, roles_error) = match self.role_names(visit, db) {
            Ok(names) => (
                names
                    .iter()
                    .map(|name| {
                        let value = binding_value(name, db);
                        json!({"name": name, "checked": ticked.contains(&value.as_str()),
                        "value": value})
                    })
                    .collect::<Vec<Value>>(),
                None,
            ),
            Err(why) => (Vec::new(), Some(why)),
        };
        self.page(
            visit,
            status,
            "pages/users.html",
            "Users",
            "users",
            json!({
                "db_name": db,
                "users": users,
                "roles": roles,
                "roles_error": roles_error,
                "errors": errors,
                "notice": notice.filter(|notice| !notice.is_empty()),
                "auth_off": !self.backend.server_info().auth_enabled,
                "form": {
                    "username": field(form, "username"),
                    "more_roles": field(form, "more_roles"),
                },
            }),
        )
    }

    /// `GET /users?db=`: the users of a database, and the form that
    /// creates one.
    pub(super) fn users_page(
        &self,
        visit: &Visit,
        request: &Request,
    ) -> Result<Response, PageError> {
        self.users_rendered(
            visit,
            database_of(request),
            None,
            request.query("notice"),
            &[],
        )
    }

    /// `POST /users?db=`: `createUser`.
    pub(super) fn create_user(
        &self,
        visit: &Visit,
        request: &Request,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let db = database_of(request);
        let name = field(form, "username");
        let password = Zeroizing::new(field(form, "password").to_string());
        let refused = if name.is_empty() || password.is_empty() {
            (400, "A user name and a password are required.".to_string())
        } else {
            match roles_of(form) {
                Err(why) => (400, why),
                Ok(roles) => match client::create_user(visit.conn, db, name, &password, roles) {
                    Ok(()) => {
                        log::info!("admin console: the user {name:?} of {db:?} created");
                        return Ok(done(db, "users", &format!("Created user {name}.")));
                    }
                    Err(e) => {
                        let (status, message) = refusal_without(e, &[password.as_str()])?;
                        log::warn!(
                            "admin console: creating the user {name:?} of {db:?} was refused: \
                             {message:?}"
                        );
                        (status, message)
                    }
                },
            }
        };
        self.users_rendered(visit, db, Some((refused.0, vec![refused.1])), None, form)
    }

    fn password_modal(
        &self,
        status: u16,
        db: &str,
        user: &str,
        error: Option<&str>,
    ) -> Result<Response, PageError> {
        self.fragment(
            status,
            "partials/user_password_modal.html",
            &json!({"db_name": db, "username": user, "error": error}),
        )
    }

    /// `GET /users/{db}/{user}/password`: the modal that asks for a new
    /// password, twice.
    pub(super) fn user_password_modal(&self, db: &str, user: &str) -> Result<Response, PageError> {
        self.password_modal(200, db, user, None)
    }

    /// `POST /users/{db}/{user}/password`: `updateUser` with the new
    /// password. Empty and announcing `user-changed`; or the modal again,
    /// its fields empty, with why not.
    pub(super) fn set_user_password(
        &self,
        visit: &Visit,
        db: &str,
        user: &str,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let password = Zeroizing::new(field(form, "password").to_string());
        let confirm = Zeroizing::new(field(form, "confirm").to_string());
        let again = |status: u16, why: &str| {
            self.password_modal(status, db, user, Some(why))
                .map(into_modal)
        };
        if password.is_empty() {
            return again(400, "Password is required.");
        }
        if *password != *confirm {
            return again(400, "Passwords do not match.");
        }
        match client::set_user_password(visit.conn, db, user, &password) {
            Ok(()) => {
                log::info!("admin console: the password of the user {user:?} of {db:?} changed");
                Ok(Response::html(200, String::new()).with_header("HX-Trigger", "user-changed"))
            }
            Err(e) => {
                let (status, message) = refusal_without(e, &[password.as_str()])?;
                log::warn!(
                    "admin console: changing the password of the user {user:?} of {db:?} was \
                     refused: {message:?}"
                );
                again(status, &message)
            }
        }
    }

    /// `GET /users/{db}/{user}/roles`: the modal that ticks the user's
    /// roles. Offered: the roles of the user's database and of `admin`,
    /// as the server lists them, and every role the user has now, so that
    /// applying the form unchanged changes nothing.
    pub(super) fn user_roles_modal(
        &self,
        visit: &Visit,
        db: &str,
        user: &str,
    ) -> Result<Response, PageError> {
        let found = client::get_user(visit.conn, db, user)
            .map_err(PageError::from_client)?
            .ok_or_else(|| PageError::not_found("There is no such user."))?;
        let current: Vec<(String, String)> = array_of(&found, "roles")
            .iter()
            .filter_map(Bson::as_document)
            .map(|role| {
                (
                    role.get_str("role").unwrap_or_default().to_string(),
                    role.get_str("db").unwrap_or_default().to_string(),
                )
            })
            .collect();
        let mut offered: Vec<(String, String)> = Vec::new();
        let mut roles_error = None;
        let mut databases = vec![db];
        if db != "admin" {
            databases.push("admin");
        }
        for of in databases {
            match self.role_names(visit, of) {
                Ok(names) => offered.extend(names.into_iter().map(|name| (name, of.to_string()))),
                Err(why) => roles_error = Some(why),
            }
        }
        for binding in &current {
            if !offered.contains(binding) {
                offered.push(binding.clone());
            }
        }
        let rows: Vec<Value> = offered
            .iter()
            .map(|(role, of)| {
                json!({
                    "label": format!("{role}@{of}"),
                    "value": binding_value(role, of),
                    "checked": current.contains(&(role.clone(), of.clone())),
                })
            })
            .collect();
        self.fragment(
            200,
            "partials/user_roles_modal.html",
            &json!({"db_name": db, "username": user, "rows": rows, "roles_error": roles_error}),
        )
    }

    /// `POST /users/{db}/{user}/roles`: `updateUser` with the roles
    /// ticked, which become the user's roles.
    pub(super) fn set_user_roles(
        &self,
        visit: &Visit,
        db: &str,
        user: &str,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let refused = match roles_of(form) {
            Err(why) => (400, why),
            Ok(roles) => match client::set_user_roles(visit.conn, db, user, roles) {
                Ok(()) => {
                    log::info!("admin console: the roles of the user {user:?} of {db:?} changed");
                    return Ok(reload("users", db));
                }
                Err(e) => {
                    let (status, message) = write_refusal(e)?;
                    log::warn!(
                        "admin console: changing the roles of the user {user:?} of {db:?} was \
                         refused: {message:?}"
                    );
                    (status, message)
                }
            },
        };
        Ok(self.error_modal(&PageError {
            status: refused.0,
            summary: refused.1,
            detail: None,
        }))
    }

    /// `GET /users/{db}/{user}/drop-confirm`: the modal that asks for the
    /// user's name before the user is dropped.
    pub(super) fn user_drop_confirm(
        &self,
        visit: &Visit,
        db: &str,
        user: &str,
    ) -> Result<Response, PageError> {
        let own = visit
            .login
            .is_some_and(|login| login.db == db && login.user == user);
        self.fragment(
            200,
            "partials/user_drop_modal.html",
            &json!({"db_name": db, "username": user, "own": own}),
        )
    }

    /// `DELETE /users/{db}/{user}`: `dropUser`.
    pub(super) fn drop_user(
        &self,
        visit: &Visit,
        db: &str,
        user: &str,
    ) -> Result<Response, PageError> {
        match client::drop_user(visit.conn, db, user) {
            Ok(()) => {
                log::info!("admin console: the user {user:?} of {db:?} dropped");
                Ok(reload("users", db))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!(
                    "admin console: dropping the user {user:?} of {db:?} was refused: {message:?}"
                );
                Ok(self.error_modal(&PageError {
                    status,
                    summary: message,
                    detail: None,
                }))
            }
        }
    }

    // ---- roles ------------------------------------------------------------

    fn roles_rendered(
        &self,
        visit: &Visit,
        db: &str,
        refused: Option<(u16, String)>,
        notice: Option<&str>,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let (mut status, roles, mut errors) = match client::list_roles(visit.conn, db, true) {
            Ok(roles) => (200, roles, Vec::new()),
            Err(e) => {
                let (status, message) = refusal(e)?;
                log::warn!("admin console: rolesInfo on {db:?} was refused: {message:?}");
                (status, Vec::new(), vec![message])
            }
        };
        if let Some((refused, message)) = refused {
            status = refused;
            errors.insert(0, message);
        }
        let mut rows: Vec<Value> = roles.iter().map(role_row).collect();
        // The roles someone made first, then the server's own; each by name.
        rows.sort_by(|a, b| {
            let key = |row: &Value| {
                (
                    row["builtin"].as_bool().unwrap_or_default(),
                    row["name"].as_str().unwrap_or_default().to_string(),
                )
            };
            key(a).cmp(&key(b))
        });
        self.page(
            visit,
            status,
            "pages/roles.html",
            "Roles",
            "roles",
            json!({
                "db_name": db,
                "rows": rows,
                "errors": errors,
                "notice": notice.filter(|notice| !notice.is_empty()),
                "form": {
                    "name": field(form, "name"),
                    "privileges": field(form, "privileges"),
                    "roles": field(form, "roles"),
                },
            }),
        )
    }

    /// `GET /roles?db=`: the roles of a database with what each allows,
    /// and the form that creates one.
    pub(super) fn roles_page(
        &self,
        visit: &Visit,
        request: &Request,
    ) -> Result<Response, PageError> {
        self.roles_rendered(
            visit,
            database_of(request),
            None,
            request.query("notice"),
            &[],
        )
    }

    /// `POST /roles?db=`: `createRole`.
    pub(super) fn create_role(
        &self,
        visit: &Visit,
        request: &Request,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let db = database_of(request);
        let name = field(form, "name");
        let typed = json_array(field(form, "privileges"), "Privileges")
            .and_then(|privileges| Ok((privileges, json_array(field(form, "roles"), "Roles")?)));
        let refused = match typed {
            _ if name.is_empty() => (400, "Role name is required.".to_string()),
            Err(why) => (400, why),
            Ok((privileges, roles)) => {
                match client::create_role(visit.conn, db, name, privileges, roles) {
                    Ok(()) => {
                        log::info!("admin console: the role {name:?} of {db:?} created");
                        return Ok(done(db, "roles", &format!("Created role {name}.")));
                    }
                    Err(e) => {
                        let (status, message) = write_refusal(e)?;
                        log::warn!(
                            "admin console: creating the role {name:?} of {db:?} was refused: \
                             {message:?}"
                        );
                        (status, message)
                    }
                }
            }
        };
        self.roles_rendered(visit, db, Some(refused), None, form)
    }

    fn role_modal(
        &self,
        status: u16,
        db: &str,
        role: &str,
        privileges: &str,
        roles: &str,
        error: Option<&str>,
    ) -> Result<Response, PageError> {
        self.fragment(
            status,
            "partials/role_edit_modal.html",
            &json!({"db_name": db, "role_name": role, "privileges": privileges, "roles": roles,
            "error": error}),
        )
    }

    /// `GET /roles/{db}/{role}/edit`: the modal with the role's own
    /// privileges and the roles it inherits, to change.
    pub(super) fn role_edit_modal(
        &self,
        visit: &Visit,
        db: &str,
        role: &str,
    ) -> Result<Response, PageError> {
        let found = client::get_role(visit.conn, db, role)
            .map_err(PageError::from_client)?
            .ok_or_else(|| PageError::not_found("There is no such role."))?;
        self.role_modal(
            200,
            db,
            role,
            &pretty_array(&array_of(&found, "privileges"))?,
            &pretty_array(&array_of(&found, "roles"))?,
            None,
        )
    }

    /// `POST /roles/{db}/{role}`: `updateRole` with the privileges and the
    /// roles typed, which replace the role's own.
    pub(super) fn update_role(
        &self,
        visit: &Visit,
        db: &str,
        role: &str,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let (privileges, roles) = (field(form, "privileges"), field(form, "roles"));
        let typed = json_array(privileges, "Privileges")
            .and_then(|parsed| Ok((parsed, json_array(roles, "Roles")?)));
        let refused = match typed {
            Err(why) => (400, why),
            Ok((parsed, inherited)) => {
                match client::update_role(visit.conn, db, role, parsed, inherited) {
                    Ok(()) => {
                        log::info!("admin console: the role {role:?} of {db:?} changed");
                        return Ok(reload("roles", db));
                    }
                    Err(e) => {
                        let (status, message) = write_refusal(e)?;
                        log::warn!(
                            "admin console: changing the role {role:?} of {db:?} was refused: \
                             {message:?}"
                        );
                        (status, message)
                    }
                }
            }
        };
        self.role_modal(refused.0, db, role, privileges, roles, Some(&refused.1))
            .map(into_modal)
    }

    /// `GET /roles/{db}/{role}/drop-confirm`.
    pub(super) fn role_drop_confirm(&self, db: &str, role: &str) -> Result<Response, PageError> {
        self.fragment(
            200,
            "partials/role_drop_modal.html",
            &json!({"db_name": db, "role_name": role}),
        )
    }

    /// `DELETE /roles/{db}/{role}`: `dropRole`.
    pub(super) fn drop_role(
        &self,
        visit: &Visit,
        db: &str,
        role: &str,
    ) -> Result<Response, PageError> {
        match client::drop_role(visit.conn, db, role) {
            Ok(()) => {
                log::info!("admin console: the role {role:?} of {db:?} dropped");
                Ok(reload("roles", db))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!(
                    "admin console: dropping the role {role:?} of {db:?} was refused: {message:?}"
                );
                Ok(self.error_modal(&PageError {
                    status,
                    summary: message,
                    detail: None,
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn form(fields: &[(&str, &str)]) -> Vec<(String, String)> {
        fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_password_is_taken_out_of_whatever_quotes_it() {
        assert_eq!(
            scrubbed(
                "not authorized to execute { createUser: \"x\", pwd: \"s3cret-pw\" }",
                &["s3cret-pw"]
            ),
            "not authorized to execute { createUser: \"x\", pwd: \"<redacted>\" }"
        );
        assert_eq!(
            scrubbed("nothing of it", &["s3cret-pw", ""]),
            "nothing of it"
        );
        let (status, message) = refusal_without(
            ClientError::Command {
                code: Some(13),
                code_name: None,
                message: "refused: pw-1 and pw-1 again".to_string(),
            },
            &["pw-1"],
        )
        .unwrap();
        assert_eq!(
            (status, message.as_str()),
            (403, "refused: <redacted> and <redacted> again")
        );
        let ended = refusal_without(
            ClientError::Shape("a reply quoting pw-1".to_string()),
            &["pw-1"],
        )
        .unwrap_err();
        assert!(!ended.summary.contains("pw-1"), "{}", ended.summary);
        assert!(!ended.detail.unwrap().contains("pw-1"));
    }

    #[test]
    fn the_roles_of_a_form_are_its_ticks_and_its_array() {
        let hostile = "a\"@b <c>";
        let roles = roles_of(&form(&[
            ("roles", &binding_value("read", "shop")),
            ("roles", &binding_value(hostile, "x@y")),
            ("username", "ann"),
            (
                "more_roles",
                r#"["dbAdmin", {"role": "read", "db": "shop"}, {"role": "root", "db": "admin"}]"#,
            ),
        ]))
        .unwrap();
        assert_eq!(
            roles,
            vec![
                Bson::Document(doc! {"role": "read", "db": "shop"}),
                Bson::Document(doc! {"role": hostile, "db": "x@y"}),
                Bson::String("dbAdmin".to_string()),
                Bson::Document(doc! {"role": "root", "db": "admin"}),
            ]
        );
        assert_eq!(roles_of(&form(&[])), Ok(Vec::new()));
        assert_eq!(
            roles_of(&form(&[("roles", "read@shop")])),
            Err("A role in the form could not be read.".to_string())
        );
        assert_eq!(
            roles_of(&form(&[("more_roles", "{}")])),
            Err("More roles must be a JSON array.".to_string())
        );
        assert!(roles_of(&form(&[("more_roles", "[nope")]))
            .unwrap_err()
            .starts_with("More roles is not valid JSON"));
    }

    #[test]
    fn a_role_is_listed_with_what_it_allows() {
        let row = role_row(&doc! {
            "role": "auditor", "db": "admin", "isBuiltin": false,
            "privileges": [
                {"resource": {"db": "shop", "collection": ""}, "actions": ["find", "insert"]},
                {"resource": {"cluster": true}, "actions": ["serverStatus"]},
            ],
            "roles": [{"role": "read", "db": "admin"}],
        });
        assert_eq!(row["name"], json!("auditor"));
        assert_eq!(row["builtin"], json!(false));
        assert_eq!(row["inherits"], json!(["read@admin"]));
        assert_eq!(
            row["privileges"],
            json!([
                {"resource": r#"{"db":"shop","collection":""}"#, "actions": ["find", "insert"]},
                {"resource": r#"{"cluster":true}"#, "actions": ["serverStatus"]},
            ])
        );
        // A built-in role listed without its privileges has none to show.
        let bare = role_row(&doc! {"role": "read", "db": "shop", "isBuiltin": true, "roles": []});
        assert_eq!(bare["builtin"], json!(true));
        assert_eq!(bare["privileges"], json!([]));
    }

    #[test]
    fn only_a_delete_of_a_user_drops_one() {
        let dropped = |method: &str, url: &str| Pages::user_dropped_by(&Request::new(method, url));
        assert_eq!(
            dropped("DELETE", "/users/admin/a%2Fb"),
            Some(("admin".to_string(), "a/b".to_string()))
        );
        assert_eq!(dropped("POST", "/users/admin/ann"), None);
        assert_eq!(dropped("DELETE", "/users/admin/ann/roles"), None);
        assert_eq!(dropped("DELETE", "/roles/admin/ann"), None);
    }
}
