use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use chrono::{Datelike, Duration, Utc};
use rcgen::{
    date_time_ymd, BasicConstraints, CertificateParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType,
};

pub struct CertPaths {
    pub server_cert: PathBuf,
    pub server_key: PathBuf,
    pub ca_cert: PathBuf,
}

pub fn ensure_local_certs(config_dir: &Path, lan_ips: &[String]) -> Result<CertPaths, String> {
    fs::create_dir_all(config_dir).map_err(|e| e.to_string())?;
    let ca_cert_path = config_dir.join("WarpGate-CA.crt");
    let ca_key_path = config_dir.join("WarpGate-CA.key");
    let srv_cert_path = config_dir.join("local_cert.pem");
    let srv_key_path = config_dir.join("local_key.pem");
    let san_stamp = config_dir.join(".cert_ips.txt");

    let mut ips: Vec<String> = vec!["127.0.0.1".to_string()];
    for ip in lan_ips {
        if !ip.is_empty() && !ips.contains(ip) {
            ips.push(ip.clone());
        }
    }
    ips.sort();
    let ips_sig = format!("v2:{}", ips.join(","));

    let now = Utc::now();
    let nb = now - Duration::days(1);
    let ca_na = now + Duration::days(3650);
    let srv_na = now + Duration::days(800);

    let make_ca_params = || {
        let mut params = CertificateParams::default();
        params.not_before = date_time_ymd(nb.year(), nb.month() as u8, nb.day() as u8);
        params.not_after = date_time_ymd(ca_na.year(), ca_na.month() as u8, ca_na.day() as u8);
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, "WarpGate Local Root CA");
        dn.push(DnType::OrganizationName, "WarpGate");
        params.distinguished_name = dn;
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.use_authority_key_identifier_extension = true;
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
        ];
        params
    };

    // 1. Load or generate persistent local Root CA
    let (ca_cert, ca_key) = if ca_cert_path.is_file() && ca_key_path.is_file() {
        let key_pem = fs::read_to_string(&ca_key_path).map_err(|e| e.to_string())?;
        let key = KeyPair::from_pem(&key_pem).map_err(|e| e.to_string())?;
        let cert = make_ca_params().self_signed(&key).map_err(|e| e.to_string())?;
        (cert, key)
    } else {
        let key = KeyPair::generate().map_err(|e| e.to_string())?;
        let cert = make_ca_params().self_signed(&key).map_err(|e| e.to_string())?;
        fs::write(&ca_key_path, key.serialize_pem()).map_err(|e| e.to_string())?;
        fs::write(&ca_cert_path, cert.pem()).map_err(|e| e.to_string())?;
        (cert, key)
    };

    let prev_sig = fs::read_to_string(&san_stamp).unwrap_or_default();
    if srv_cert_path.is_file() && srv_key_path.is_file() && prev_sig.trim() == ips_sig {
        return Ok(CertPaths {
            server_cert: srv_cert_path,
            server_key: srv_key_path,
            ca_cert: ca_cert_path,
        });
    }

    // 2. Generate CA-signed leaf certificate for localhost + LAN IPs

    let mut srv_params = CertificateParams::default();
    srv_params.not_before = date_time_ymd(nb.year(), nb.month() as u8, nb.day() as u8);
    srv_params.not_after = date_time_ymd(srv_na.year(), srv_na.month() as u8, srv_na.day() as u8);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "WarpGate Local Server");
    srv_params.distinguished_name = dn;
    srv_params.is_ca = IsCa::NoCa;
    srv_params.use_authority_key_identifier_extension = true;
    srv_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

    let mut sans = vec![SanType::DnsName("localhost".try_into().map_err(|e: rcgen::Error| e.to_string())?)];
    for ip_str in &ips {
        if let Ok(addr) = ip_str.parse::<IpAddr>() {
            sans.push(SanType::IpAddress(addr));
        }
    }
    srv_params.subject_alt_names = sans;

    let srv_key = KeyPair::generate().map_err(|e| e.to_string())?;
    let srv_cert = srv_params
        .signed_by(&srv_key, &ca_cert, &ca_key)
        .map_err(|e| e.to_string())?;

    fs::write(&srv_key_path, srv_key.serialize_pem()).map_err(|e| e.to_string())?;
    fs::write(&srv_cert_path, srv_cert.pem()).map_err(|e| e.to_string())?;
    let _ = fs::write(&san_stamp, &ips_sig);

    Ok(CertPaths {
        server_cert: srv_cert_path,
        server_key: srv_key_path,
        ca_cert: ca_cert_path,
    })
}
