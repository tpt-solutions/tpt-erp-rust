//! Geofencing: containment tests and distance math for fleet zones.
//!
//! A [`Geofence`] is either a [`Geofence::Circle`] (center + radius) or a
//! [`Geofence::Polygon`] (an ordered ring of [`LatLng`] vertices). Both expose a
//! total [`Geofence::contains`] predicate, and [`Geofence::crossing`] turns a GPS
//! position sample into a zone **entry/exit** [`ZoneEvent`] suitable for publishing on
//! `tpt-erp-bus`.

use serde::{Deserialize, Serialize};

/// A geographic coordinate (decimal degrees). On the wire each axis is a decimal string with six
/// places (see [`latitude`] and [`longitude`]).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LatLng {
    #[serde(with = "latitude")]
    pub lat: f64,
    #[serde(with = "longitude")]
    pub lng: f64,
}

impl LatLng {
    pub fn new(lat: f64, lng: f64) -> Self {
        Self { lat, lng }
    }
}

/// Coordinates as decimal strings with six places (decided 2026-12-16, `docs/domains/tms.md`). A string
/// is exact on the wire, where a binary float is not. The server writes six places. It reads a string
/// or a number, and refuses a value that is not finite or is outside the axis's range.
pub mod latitude {
    use super::degree_serde;
    pub fn serialize<S: serde::Serializer>(value: &f64, s: S) -> Result<S::Ok, S::Error> {
        degree_serde::write(*value, s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        degree_serde::read(d, 90.0)
    }
    /// The same, for an optional field: absent or `null` is `None`.
    pub mod optional {
        use super::super::degree_serde;
        pub fn deserialize<'de, D: serde::Deserializer<'de>>(
            d: D,
        ) -> Result<Option<f64>, D::Error> {
            degree_serde::read_optional(d, 90.0)
        }
    }
}

/// The longitude counterpart of [`latitude`]: range -180 to 180.
pub mod longitude {
    use super::degree_serde;
    pub fn serialize<S: serde::Serializer>(value: &f64, s: S) -> Result<S::Ok, S::Error> {
        degree_serde::write(*value, s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        degree_serde::read(d, 180.0)
    }
    /// The same, for an optional field: absent or `null` is `None`.
    pub mod optional {
        use super::super::degree_serde;
        pub fn deserialize<'de, D: serde::Deserializer<'de>>(
            d: D,
        ) -> Result<Option<f64>, D::Error> {
            degree_serde::read_optional(d, 180.0)
        }
    }
}

mod degree_serde {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn write<S: Serializer>(value: f64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{value:.6}"))
    }

    pub(super) fn read<'de, D: Deserializer<'de>>(d: D, limit: f64) -> Result<f64, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Number(f64),
        }
        let value = match Raw::deserialize(d)? {
            Raw::Text(text) => text
                .trim()
                .parse::<f64>()
                .map_err(|_| D::Error::custom("a coordinate must be a decimal number"))?,
            Raw::Number(number) => number,
        };
        if !value.is_finite() || value.abs() > limit {
            return Err(D::Error::custom(format!(
                "a coordinate must be a finite number between -{limit} and {limit}"
            )));
        }
        Ok(value)
    }

    pub(super) fn read_optional<'de, D: Deserializer<'de>>(
        d: D,
        limit: f64,
    ) -> Result<Option<f64>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Number(f64),
        }
        let raw = Option::<Raw>::deserialize(d)?;
        let Some(raw) = raw else { return Ok(None) };
        let value = match raw {
            Raw::Text(text) => text
                .trim()
                .parse::<f64>()
                .map_err(|_| D::Error::custom("a coordinate must be a decimal number"))?,
            Raw::Number(number) => number,
        };
        if !value.is_finite() || value.abs() > limit {
            return Err(D::Error::custom(format!(
                "a coordinate must be a finite number between -{limit} and {limit}"
            )));
        }
        Ok(Some(value))
    }
}

/// Mean Earth radius in kilometers (WGS-84 average).
const EARTH_RADIUS_KM: f64 = 6371.0088;

fn to_rad(deg: f64) -> f64 {
    deg * std::f64::consts::PI / 180.0
}

/// Great-circle distance between two coordinates, in kilometers.
pub fn haversine_km(a: LatLng, b: LatLng) -> f64 {
    let dlat = to_rad(b.lat - a.lat);
    let dlng = to_rad(b.lng - a.lng);
    let lat1 = to_rad(a.lat);
    let lat2 = to_rad(b.lat);

    let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlng / 2.0).sin().powi(2);
    let c = 2.0 * h.sqrt().asin();
    EARTH_RADIUS_KM * c
}

/// A fleet zone: a circle or a polygon ring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Geofence {
    /// A circle defined by a center and a radius in meters.
    Circle { center: LatLng, radius_m: f64 },
    /// A polygon ring (vertices in order; implicitly closed).
    Polygon { points: Vec<LatLng> },
}

impl Geofence {
    /// Whether `point` lies inside the fence.
    pub fn contains(&self, point: LatLng) -> bool {
        match self {
            Geofence::Circle { center, radius_m } => {
                let km = haversine_km(*center, point);
                km * 1000.0 <= *radius_m
            }
            Geofence::Polygon { points } => point_in_polygon(point, points),
        }
    }

    /// If `point` is on the *inside* of the fence while `previous` was outside, this is
    /// an `entered` event; if `point` is outside while `previous` was inside, an `exit`.
    /// Returns `None` when the membership did not change (stable inside or outside).
    pub fn crossing(&self, previous: LatLng, point: LatLng) -> Option<ZoneEvent> {
        let was_inside = self.contains(previous);
        let is_inside = self.contains(point);
        if was_inside == is_inside {
            return None;
        }
        Some(ZoneEvent {
            entered: is_inside,
            point,
        })
    }
}

/// A zone entry/exit event emitted as a vehicle crosses a fence boundary.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ZoneEvent {
    /// `true` when the vehicle entered the zone, `false` on exit.
    pub entered: bool,
    /// The coordinate at the moment of crossing.
    pub point: LatLng,
}

/// Ray-casting point-in-polygon test (even-odd rule). A degenerate (≤2 vertex) ring is
/// never considered containing.
fn point_in_polygon(p: LatLng, poly: &[LatLng]) -> bool {
    if poly.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[j];
        let intersect = ((a.lat > p.lat) != (b.lat > p.lat))
            && (p.lng < (b.lng - a.lng) * (p.lat - a.lat) / (b.lat - a.lat) + a.lng);
        if intersect {
            inside = !inside;
        }
        j = i;
    }
    inside
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinates_travel_as_six_place_strings_and_are_range_checked() {
        let json = serde_json::to_value(LatLng::new(40.7, -74.0)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "lat": "40.700000", "lng": "-74.000000" })
        );
        let back: LatLng = serde_json::from_value(json).unwrap();
        assert_eq!(back, LatLng::new(40.7, -74.0));

        // A number is still read, for a device that sends one.
        let number: LatLng =
            serde_json::from_value(serde_json::json!({ "lat": 40.7, "lng": -74 })).unwrap();
        assert_eq!(number.lng, -74.0);

        assert!(
            serde_json::from_value::<LatLng>(serde_json::json!({ "lat": "91", "lng": "0" }))
                .is_err()
        );
        assert!(
            serde_json::from_value::<LatLng>(serde_json::json!({ "lat": "0", "lng": "181" }))
                .is_err()
        );
        assert!(
            serde_json::from_value::<LatLng>(serde_json::json!({ "lat": "abc", "lng": "0" }))
                .is_err()
        );
        assert!(
            serde_json::from_value::<LatLng>(serde_json::json!({ "lat": "NaN", "lng": "0" }))
                .is_err()
        );
    }

    #[test]
    fn haversine_known_distance() {
        // ~111 km between two points 1 degree apart in latitude near the equator.
        let a = LatLng::new(0.0, 0.0);
        let b = LatLng::new(1.0, 0.0);
        let d = haversine_km(a, b);
        assert!((d - 111.0).abs() < 1.0, "got {d}");
    }

    #[test]
    fn circle_containment() {
        let fence = Geofence::Circle {
            center: LatLng::new(40.0, -73.0),
            radius_m: 1000.0,
        };
        assert!(fence.contains(LatLng::new(40.0001, -73.0)));
        assert!(!fence.contains(LatLng::new(40.02, -73.0)));
    }

    #[test]
    fn polygon_containment_and_crossing() {
        // A unit square around the origin.
        let square = Geofence::Polygon {
            points: vec![
                LatLng::new(0.0, 0.0),
                LatLng::new(0.0, 1.0),
                LatLng::new(1.0, 1.0),
                LatLng::new(1.0, 0.0),
            ],
        };
        assert!(square.contains(LatLng::new(0.5, 0.5)));
        assert!(!square.contains(LatLng::new(-0.5, 0.5)));

        // Cross from outside to inside.
        let ev = square.crossing(LatLng::new(-0.5, 0.5), LatLng::new(0.5, 0.5));
        assert_eq!(
            ev,
            Some(ZoneEvent {
                entered: true,
                point: LatLng::new(0.5, 0.5)
            })
        );

        // Stable inside => no event.
        assert_eq!(
            square.crossing(LatLng::new(0.4, 0.4), LatLng::new(0.6, 0.6)),
            None
        );
    }
}
