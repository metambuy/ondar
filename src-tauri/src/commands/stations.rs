//! Station directory commands. Thin: validate nothing the service does not validate itself,
//! forward to `StationsHandle`, map the error. Every one is `async` and awaits a reply from
//! the service's DB thread — a command never blocks the main thread, and a fetch in flight
//! never delays a cache read or a store call (M3a plan, F3). Results carry their provenance
//! (`source`, `age_secs`, `refreshing`), so the page can be honest about an expired list.

use tauri::State;

use ondar_stations::{
    DirectoryState, ListedCountries, ListedStations, SearchHits, SearchResult, SearchScope, Station,
};

use crate::AppState;
use crate::error::OndarError;

#[tauri::command]
pub async fn list_countries(state: State<'_, AppState>) -> Result<ListedCountries, OndarError> {
    Ok(state.stations.list_countries().await?)
}

/// `country_code`: ISO 3166-1 alpha-2, any case, or `""`: the directory's stations with no country.
#[tauri::command]
pub async fn list_stations(
    state: State<'_, AppState>,
    country_code: String,
) -> Result<ListedStations, OndarError> {
    Ok(state.stations.list_stations(&country_code).await?)
}

/// Server-side search (offline: a local search over the cached lists), ranked, uncapped.
#[tauri::command]
pub async fn search_stations(
    state: State<'_, AppState>,
    query: String,
) -> Result<Vec<Station>, OndarError> {
    if query.trim().is_empty() {
        return Err(OndarError::InvalidArgument("query is empty".into()));
    }
    Ok(state.stations.search_stations(&query).await?)
}

/// The search within one country (M5a): the uuids of the stored list's rows whose folded name
/// holds the folded query, in rank order, every match, and their count; never a fetch. A blank
/// query or a bad code is `invalid_argument`.
#[tauri::command]
pub async fn search_country(
    state: State<'_, AppState>,
    country_code: String,
    query: String,
) -> Result<SearchHits, OndarError> {
    Ok(state.stations.search_country(&country_code, &query).await?)
}

/// The search (M5a part 2): the best `limit` rows (1 to 200) whose folded name holds the folded
/// query, whole and in rank order, with every match counted, across countries or within one. Over
/// the directory, or the country's stored list while there is none (`basis`); never a fetch. A
/// blank query or a bad code is `invalid_argument`.
#[tauri::command]
pub async fn search(
    state: State<'_, AppState>,
    query: String,
    scope: SearchScope,
    limit: usize,
) -> Result<SearchResult, OndarError> {
    Ok(state.stations.search(&query, &scope, limit).await?)
}

/// The search field opened: fetch the directory if there is none or it is a week old, unless a
/// fetch is running. Answers the state at once; the fetch's end is `directory:state`.
#[tauri::command]
pub async fn directory_ensure(state: State<'_, AppState>) -> Result<DirectoryState, OndarError> {
    Ok(state.stations.directory_ensure().await?)
}

/// Where the directory stands, for the page's mount; never a fetch.
#[tauri::command]
pub async fn directory_state(state: State<'_, AppState>) -> Result<DirectoryState, OndarError> {
    Ok(state.stations.directory_state().await?)
}

#[tauri::command]
pub async fn list_favourites(state: State<'_, AppState>) -> Result<Vec<Station>, OndarError> {
    Ok(state.stations.list_favourites().await?)
}

#[tauri::command]
pub async fn add_favourite(state: State<'_, AppState>, station: Station) -> Result<(), OndarError> {
    Ok(state.stations.add_favourite(station).await?)
}

#[tauri::command]
pub async fn remove_favourite(
    state: State<'_, AppState>,
    uuid: String,
) -> Result<bool, OndarError> {
    Ok(state.stations.remove_favourite(&uuid).await?)
}

#[tauri::command]
pub async fn list_recents(state: State<'_, AppState>) -> Result<Vec<Station>, OndarError> {
    Ok(state.stations.list_recents().await?)
}
