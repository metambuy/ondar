//! Error type returned by every Tauri command. Serialised as `{ code, message }` so the UI
//! can branch on `code` without parsing strings.

use ondar_stations::{ClientError, ServiceError};
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum OndarError {
    #[error("{0}")]
    InvalidArgument(String),
    /// The station directory answered, but not with a list that can be used: a status that is not
    /// retried, a truncated or unreadable answer, an empty countries list.
    #[error("{0}")]
    Stations(String),
    /// The station directory could not be reached at all: every attempt failed, or the budget ran
    /// out (0.1.8: the page's one sentence about the internet connection).
    #[error("{0}")]
    StationsUnreachable(String),
    /// Ondar's own station data cannot be read or written: the cache refused, or the service
    /// behind it is not running.
    #[error("{0}")]
    StationsData(String),
    /// The no-country list, asked for with no directory stored.
    #[error("{0}")]
    NoDirectory(String),
    /// The in-app update: no update pending when the install was asked for, or the plugin's
    /// download, signature or install failure (logged at ERROR with the cause; the message
    /// carries it too).
    #[error("{0}")]
    Updater(String),
}

impl From<ServiceError> for OndarError {
    /// Which sentence the page shows is decided here, by the code; the text is in the log already
    /// (`ondar-stations` writes it, once per failure).
    fn from(e: ServiceError) -> Self {
        let text = e.to_string();
        match e {
            ServiceError::InvalidCountry(c) => {
                OndarError::InvalidArgument(format!("invalid country code {c:?}"))
            }
            ServiceError::InvalidQuery => OndarError::InvalidArgument("the query is blank".into()),
            ServiceError::Client(ClientError::Exhausted { .. }) => {
                OndarError::StationsUnreachable(text)
            }
            ServiceError::Client(_) => OndarError::Stations(text),
            ServiceError::Cache(_) | ServiceError::Closed | ServiceError::Unavailable(_) => {
                OndarError::StationsData(text)
            }
            ServiceError::NoDirectory => OndarError::NoDirectory(text),
        }
    }
}

#[derive(Serialize)]
struct Payload<'a> {
    code: &'static str,
    message: &'a str,
}

impl Serialize for OndarError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (code, message) = match self {
            OndarError::InvalidArgument(m) => ("invalid_argument", m.as_str()),
            OndarError::Stations(m) => ("stations", m.as_str()),
            OndarError::StationsUnreachable(m) => ("stations_unreachable", m.as_str()),
            OndarError::StationsData(m) => ("stations_data", m.as_str()),
            OndarError::NoDirectory(m) => ("no_directory", m.as_str()),
            OndarError::Updater(m) => ("updater", m.as_str()),
        };
        Payload { code, message }.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the wire shape the page branches on: every variant serialises to `{ code, message }`
    /// with its stable code. Fails if a code string changes or a variant is left out of
    /// `serialize`'s match (the compiler catches the omission; this pins the strings).
    #[test]
    fn every_variant_serialises_to_its_code_and_message() {
        let cases = [
            (OndarError::InvalidArgument("a".into()), "invalid_argument"),
            (OndarError::Stations("b".into()), "stations"),
            (
                OndarError::StationsUnreachable("d".into()),
                "stations_unreachable",
            ),
            (OndarError::StationsData("e".into()), "stations_data"),
            (OndarError::NoDirectory("f".into()), "no_directory"),
            (OndarError::Updater("c".into()), "updater"),
        ];
        for (err, code) in cases {
            let v = serde_json::to_value(&err).unwrap();
            assert_eq!(v["code"], code, "{err:?}");
            assert_eq!(v["message"], err.to_string(), "{err:?}");
        }
    }
    /// Pins which failure gets which code, so which sentence the page shows (0.1.8, part A2): only
    /// a directory that never answered is `stations_unreachable`; one that answered wrongly is
    /// `stations`; our own data is `stations_data`. Fails if any of them moves to another's code,
    /// as when every failure was `stations`.
    #[test]
    fn each_station_failure_has_its_code() {
        let client = [
            (
                ClientError::Exhausted {
                    last: "dns".into(),
                    attempts: 3,
                    elapsed: std::time::Duration::from_secs(3),
                },
                "stations_unreachable",
            ),
            (ClientError::Http { status: 404 }, "stations"),
            (
                ClientError::Truncated {
                    got: 1,
                    expected: Some(9),
                    reason: "short",
                },
                "stations",
            ),
            (ClientError::Parse("x".into()), "stations"),
            (ClientError::EmptyCountries, "stations"),
        ]
        .map(|(e, code)| (ServiceError::Client(e), code));
        let own = [
            (ServiceError::Cache("locked".into()), "stations_data"),
            (ServiceError::Closed, "stations_data"),
            (ServiceError::Unavailable("no file".into()), "stations_data"),
            (ServiceError::NoDirectory, "no_directory"),
            (
                ServiceError::InvalidCountry("P1".into()),
                "invalid_argument",
            ),
            (ServiceError::InvalidQuery, "invalid_argument"),
        ];
        for (e, code) in client.into_iter().chain(own) {
            let v = serde_json::to_value(OndarError::from(e.clone())).unwrap();
            assert_eq!(v["code"], code, "{e:?}");
        }
    }
}
