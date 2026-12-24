//! The list of routes, and who can use each of them.
//!
//! A route can only be added with [`Api::on`], which takes its [`Access`]. The key is checked
//! before the body is read. A test compares this list with the access that it expects, and fails
//! for a route that it does not know.
use crate::{
    AppState,
    access::{Session, Viewer},
    error::AppError,
};
use axum::{
    Router,
    extract::{FromRequestParts, Request, State},
    handler::Handler,
    http::{
        HeaderMap, HeaderValue, Method,
        header::{AUTHORIZATION, CACHE_CONTROL, VARY},
        request::Parts,
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{MethodFilter, on},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    /// Anyone. The answer only covers what the caller can read.
    Anyone,
    /// Any account, for its own records.
    Account,
}
#[derive(Clone, Debug)]
pub struct Route {
    pub method: Method,
    pub path: String,
    pub access: Access,
}

pub(crate) struct Api {
    state: AppState,
    pub(crate) router: Router<AppState>,
    pub(crate) routes: Vec<Route>,
}
impl Api {
    pub(crate) fn new(state: AppState) -> Self {
        Self {
            state,
            router: Router::new(),
            routes: Vec::new(),
        }
    }
    pub(crate) fn on<H, T>(mut self, access: Access, method: Method, path: &str, handler: H) -> Self
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        let filter = MethodFilter::try_from(method.clone()).expect("a standard method");
        let guard = middleware::from_fn_with_state((self.state.clone(), access), guard);
        self.router = self
            .router
            .route(path, on(filter, handler).route_layer(guard));
        self.routes.push(Route {
            method,
            path: path.into(),
            access,
        });
        self
    }
}

/// The key of a request. Credentials that are not a key of this server are an error, so that a
/// caller is never treated as anonymous without knowing it.
fn bearer(headers: &HeaderMap) -> Result<Option<&str>, AppError> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let (scheme, key) = value
        .to_str()
        .ok()
        .and_then(|value| value.split_once(' '))
        .ok_or(AppError::InvalidKey)?;
    if values.next().is_some() || !scheme.eq_ignore_ascii_case("bearer") {
        return Err(AppError::InvalidKey);
    }
    Ok(Some(key))
}

async fn admit(
    state: &AppState,
    access: Access,
    request: &mut Request,
) -> Result<Viewer, AppError> {
    let viewer = match bearer(request.headers())? {
        None => Viewer::Anonymous,
        Some(key) => Viewer::Account(state.db.authenticate(key).await?),
    };
    // Nothing needs it any more, and it must not end up in a log.
    request.headers_mut().remove(AUTHORIZATION);
    match (access, viewer) {
        (Access::Account, Viewer::Anonymous) => Err(AppError::MissingKey),
        (Access::Anyone | Access::Account, viewer) => Ok(viewer),
    }
}

async fn guard(
    State((state, access)): State<(AppState, Access)>,
    mut request: Request,
    next: Next,
) -> Response {
    let identified = request.headers().contains_key(AUTHORIZATION);
    let mut response = match admit(&state, access, &mut request).await {
        Ok(viewer) => {
            request.extensions_mut().insert(viewer);
            next.run(request).await
        }
        Err(error) => error.into_response(),
    };
    // A shared cache in front of the server must not give the answer of one caller to another.
    let headers = response.headers_mut();
    headers.append(VARY, HeaderValue::from_static("authorization"));
    if identified {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    response
}

/// The access to the database that `guard` granted. Without it, the request fails.
impl FromRequestParts<AppState> for Session {
    type Rejection = AppError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        let viewer = parts
            .extensions
            .get::<Viewer>()
            .ok_or(AppError::MissingKey)?;
        Ok(state.db.session(*viewer))
    }
}
