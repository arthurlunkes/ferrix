use maxminddb::{geoip2, Reader};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, LazyLock, RwLock};

use crate::config::GeoIpConfig;

type Readers = HashMap<String, Option<Arc<Reader<Vec<u8>>>>>;
static READERS: LazyLock<RwLock<Readers>> = LazyLock::new(|| RwLock::new(HashMap::new()));

fn reader(path: &str) -> Option<Arc<Reader<Vec<u8>>>> {
    if let Some(r) = READERS.read().ok().and_then(|m| m.get(path).cloned()) {
        return r;
    }
    let r = match Reader::open_readfile(path) {
        Ok(r) => Some(Arc::new(r)),
        Err(e) => {
            tracing::error!(path, error = %e, "cannot open GeoIP database");
            None
        }
    };
    if let Ok(mut m) = READERS.write() {
        m.insert(path.to_string(), r.clone());
    }
    r
}

fn text(v: Option<&str>) -> String {
    v.unwrap_or("").to_string()
}

fn coordinate(v: Option<f64>) -> String {
    v.map(|v| format!("{v:.4}")).unwrap_or_default()
}

pub fn variable(cfg: &GeoIpConfig, name: &str, ip: IpAddr) -> Option<String> {
    let field = name.strip_prefix("geoip_")?;
    match field {
        "org" | "asn" => {
            let r = reader(cfg.asn_db.as_deref()?)?;
            let asn: geoip2::Asn = r.lookup(ip).ok()?.decode().ok()??;
            Some(if field == "org" {
                text(asn.autonomous_system_organization)
            } else {
                asn.autonomous_system_number
                    .map(|n| n.to_string())
                    .unwrap_or_default()
            })
        }
        "country_code" | "country_name" | "continent_code" => {
            let path = cfg.country_db.as_deref().or(cfg.city_db.as_deref())?;
            let r = reader(path)?;
            let c: geoip2::Country = r.lookup(ip).ok()?.decode().ok()??;
            Some(text(match field {
                "country_code" => c.country.iso_code,
                "country_name" => c.country.names.english,
                _ => c.continent.code,
            }))
        }
        _ => {
            let path = cfg.city_db.as_deref()?;
            let r = reader(path)?;
            let c: geoip2::City = r.lookup(ip).ok()?.decode().ok()??;
            let region = c.subdivisions.first();
            Some(match field {
                "city" => text(c.city.names.english),
                "city_country_code" => text(c.country.iso_code),
                "region" => text(region.and_then(|s| s.iso_code)),
                "region_name" => text(region.and_then(|s| s.names.english)),
                "postal_code" => text(c.postal.code),
                "latitude" => coordinate(c.location.latitude),
                "longitude" => coordinate(c.location.longitude),
                _ => return None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn city_lookups() {
        let db = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/geoip-test.mmdb"
        );
        let cfg = GeoIpConfig {
            city_db: Some(db.into()),
            ..Default::default()
        };
        let ip: IpAddr = "203.0.113.9".parse().unwrap();
        let v = |n: &str| variable(&cfg, n, ip).unwrap_or_default();
        assert_eq!(v("geoip_country_code"), "BR");
        assert_eq!(v("geoip_country_name"), "Brazil");
        assert_eq!(v("geoip_continent_code"), "SA");
        assert_eq!(v("geoip_city"), "Florianopolis");
        assert_eq!(v("geoip_region"), "SC");
        assert_eq!(v("geoip_region_name"), "Santa Catarina");
        assert_eq!(v("geoip_postal_code"), "88000");
        assert_eq!(v("geoip_latitude"), "-27.5900");
        assert_eq!(
            variable(&cfg, "geoip_country_code", "8.8.8.8".parse().unwrap()),
            None
        );
    }
}
