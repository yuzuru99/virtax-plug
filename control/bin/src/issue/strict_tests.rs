//! A certificate the cluster's own CA signs names the key that signed it,
//! as RFC 5280 wants of every certificate a CA signs: a client that checks
//! strictly (OpenSSL's x509_strict, as Python 3.13's default context asks)
//! takes it, and the CA the installer makes is one such a client takes.

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose,
};
use x509_parser::extensions::ParsedExtension;
use x509_parser::pem::parse_x509_pem;

use super::*;

/// A CA made as the installer makes its default one
/// (installer/src/state.rs `generate_default_ca`).
fn the_installer_s_ca() -> Ca {
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "Virtax Cluster CA");
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let key = KeyPair::generate().expect("a key");
    let certificate = params.self_signed(&key).expect("signed");
    toml::from_str(&format!(
        "name = \"own\"\ncertificate = '''\n{}'''\nkey = '''\n{}'''\n",
        certificate.pem(),
        key.serialize_pem()
    ))
    .expect("the CA reads")
}

/// The authority key identifier extension of a PEM certificate: whether it
/// is critical, and whether it carries the key identifier alone (no issuer
/// name, no serial). None where it has none.
fn authority_extension(pem: &str) -> Option<(bool, bool)> {
    let (_, pem) = parse_x509_pem(pem.as_bytes()).expect("a PEM");
    let certificate = pem.parse_x509().expect("a certificate");
    certificate
        .extensions()
        .iter()
        .find_map(|extension| match extension.parsed_extension() {
            ParsedExtension::AuthorityKeyIdentifier(id) => Some((
                extension.critical,
                id.key_identifier.is_some()
                    && id.authority_cert_issuer.is_none()
                    && id.authority_cert_serial.is_none(),
            )),
            _ => None,
        })
}

/// The key identifiers a PEM certificate names: its subject's, and its
/// authority's.
fn identifiers(pem: &str) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let (_, pem) = parse_x509_pem(pem.as_bytes()).expect("a PEM");
    let certificate = pem.parse_x509().expect("a certificate");
    let (mut subject, mut authority) = (None, None);
    for extension in certificate.extensions() {
        match extension.parsed_extension() {
            ParsedExtension::SubjectKeyIdentifier(id) => subject = Some(id.0.to_vec()),
            ParsedExtension::AuthorityKeyIdentifier(id) => {
                authority = id.key_identifier.as_ref().map(|id| id.0.to_vec());
            }
            _ => {}
        }
    }
    (subject, authority)
}

#[test]
fn a_certificate_the_cluster_s_ca_signs_names_its_key_and_a_strict_client_takes_it() {
    let ca = the_installer_s_ca();
    let (chain, _, _) = issued(&ca, &[String::from("host.example")]).expect("issued");
    let leaf_end = chain.find("-----END CERTIFICATE-----").expect("a leaf") + 25;
    let leaf = &chain[..leaf_end];
    let (ca_subject, _) = identifiers(ca.certificate.as_str());
    let (_, named) = identifiers(leaf);
    assert!(ca_subject.is_some(), "the CA names its own key");
    assert_eq!(
        named, ca_subject,
        "the certificate names the key that signed it"
    );
    let Ok(version) = std::process::Command::new("openssl")
        .arg("version")
        .output()
    else {
        eprintln!("no openssl here: the strict check is not run");
        return;
    };
    assert!(version.status.success());
    let directory = tempfile::tempdir().expect("a directory");
    let (ca_file, leaf_file) = (
        directory.path().join("ca.pem"),
        directory.path().join("leaf.pem"),
    );
    std::fs::write(&ca_file, ca.certificate.as_str()).expect("written");
    std::fs::write(&leaf_file, leaf).expect("written");
    let verified = std::process::Command::new("openssl")
        .args(["verify", "-x509_strict", "-CAfile"])
        .arg(&ca_file)
        .arg(&leaf_file)
        .output()
        .expect("openssl runs");
    assert!(
        verified.status.success(),
        "openssl verify -x509_strict: {}{}",
        String::from_utf8_lossy(&verified.stdout),
        String::from_utf8_lossy(&verified.stderr)
    );
}

/// A CA an operator made with openssl, as `kind = "ca"` takes any: its
/// subject key identifier by openssl's own method when `identified`, none
/// at all when not. None where there is no openssl.
fn openssl_ca(directory: &std::path::Path, identified: bool) -> Option<Ca> {
    let (key, certificate) = (directory.join("ca.key"), directory.join("ca.pem"));
    let mut make = std::process::Command::new("openssl");
    make.args([
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-days",
        "30",
        "-subj",
        "/CN=An operator's CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);
    if !identified {
        make.args(["-addext", "subjectKeyIdentifier=none"]);
    }
    let made = make
        .arg("-keyout")
        .arg(&key)
        .arg("-out")
        .arg(&certificate)
        .output()
        .ok()?;
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let pem = |path: &std::path::Path| std::fs::read_to_string(path).expect("read");
    Some(
        toml::from_str(&format!(
            "name = \"theirs\"\ncertificate = '''\n{}'''\nkey = '''\n{}'''\n",
            pem(&certificate),
            pem(&key)
        ))
        .expect("the CA reads"),
    )
}

/// Whether openssl verifies `leaf` by `ca`, strictly or not.
fn verifies(directory: &std::path::Path, ca: &Ca, leaf: &str, strict: bool) -> (bool, String) {
    let (ca_file, leaf_file) = (directory.join("ca-in.pem"), directory.join("leaf.pem"));
    std::fs::write(&ca_file, ca.certificate.as_str()).expect("written");
    std::fs::write(&leaf_file, leaf).expect("written");
    let mut verify = std::process::Command::new("openssl");
    verify.arg("verify");
    if strict {
        verify.arg("-x509_strict");
    }
    let verified = verify
        .arg("-CAfile")
        .arg(&ca_file)
        .arg(&leaf_file)
        .output()
        .expect("openssl runs");
    (
        verified.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&verified.stdout),
            String::from_utf8_lossy(&verified.stderr)
        ),
    )
}

fn leaf_of(chain: &str) -> &str {
    &chain[..chain.find("-----END CERTIFICATE-----").expect("a leaf") + 25]
}

/// An operator's CA made by openssl, whose subject key identifier is by
/// openssl's method, not rcgen's: the leaf names that very identifier, byte
/// for byte, so that a client, strict or not, takes the chain.
#[test]
fn a_leaf_of_an_operator_s_openssl_ca_names_that_ca_s_own_key_identifier() {
    let directory = tempfile::tempdir().expect("a directory");
    let Some(ca) = openssl_ca(directory.path(), true) else {
        eprintln!("no openssl here: the operator's CA is not made");
        return;
    };
    let (chain, _, _) = issued(&ca, &[String::from("host.example")]).expect("issued");
    let leaf = leaf_of(&chain);
    let (ca_subject, _) = identifiers(ca.certificate.as_str());
    let (_, named) = identifiers(leaf);
    assert!(
        ca_subject.is_some(),
        "openssl gave the CA a subject key identifier"
    );
    let own = CertificateParams::default()
        .key_identifier(&KeyPair::from_pem(ca.key.as_str()).expect("the CA's key"));
    assert_ne!(
        Some(own),
        ca_subject,
        "rcgen's own identifier of that key is another: a leaf naming it would not match"
    );
    assert_eq!(named, ca_subject, "the leaf names the CA's own identifier");
    assert_eq!(
        authority_extension(leaf),
        Some((false, true)),
        "not critical, the key identifier alone"
    );
    for strict in [false, true] {
        let (ok, said) = verifies(directory.path(), &ca, leaf, strict);
        assert!(ok, "strict {strict}: {said}");
    }
}

/// An operator's CA with no subject key identifier: the leaf names no key
/// either, byte for byte what 0.1.28 signed, as an identifier made up here
/// would match no client's own reckoning of the CA's key; and a client that
/// is not strict takes it as before. A strict one refuses such a CA whatever
/// the leaf carries.
#[test]
fn a_leaf_of_an_operator_s_ca_with_no_key_identifier_is_taken_as_before() {
    let directory = tempfile::tempdir().expect("a directory");
    let Some(ca) = openssl_ca(directory.path(), false) else {
        eprintln!("no openssl here: the operator's CA is not made");
        return;
    };
    let (ca_subject, _) = identifiers(ca.certificate.as_str());
    assert_eq!(ca_subject, None, "the CA names no key identifier");
    let (chain, _, _) = issued(&ca, &[String::from("host.example")]).expect("issued");
    let leaf = leaf_of(&chain);
    assert_eq!(
        authority_extension(leaf),
        None,
        "a CA that names no key: the leaf names none either, as 0.1.28 signed it"
    );
    let (ok, said) = verifies(directory.path(), &ca, leaf, false);
    assert!(ok, "not strict: {said}");
    let (strict, said) = verifies(directory.path(), &ca, leaf, true);
    eprintln!("strict: {strict}: {said}");
}

/// A leaf of `ca` as 0.1.29 and before signed it: naming no key of its
/// authority, whatever the authority's certificate names.
fn signed_before(ca: &Ca) -> String {
    let signer = KeyPair::from_pem(ca.key.as_str()).expect("the CA's key");
    let authority = Issuer::from_ca_cert_pem(ca.certificate.as_str(), signer).expect("the CA");
    let key = KeyPair::generate().expect("a key");
    let params = CertificateParams::new(vec![String::from("host.example")]).expect("params");
    let leaf = params.signed_by(&key, &authority).expect("signed");
    format!("{}{}", leaf.pem(), ca.certificate.as_str())
}

/// A certificate of a CA issuer, issued, with `chain`, long before its end.
fn issued_with(chain: String) -> KeptCertificate {
    KeptCertificate {
        certificate: Some(Certificate {
            id: String::from("crt_host"),
            hostnames: vec![String::from("host.example")],
            source: Some(certificate::Source::Issuer(certificate::FromIssuer {
                issuer: String::from("own"),
            })),
            state: certificate::State::Issued as i32,
            ..Default::default()
        }),
        chain,
        ..Default::default()
    }
}

/// A leaf the cluster's CA signed before it named the key, where the CA's
/// certificate names its own, is wanted now, though far from its end: once,
/// as the leaf issued anew names the key and is not wanted again.
#[test]
fn a_leaf_signed_before_it_named_the_ca_s_key_is_issued_anew_once() {
    let ca = the_installer_s_ca();
    let now = SystemTime::now();
    let old = wanted(&issued_with(signed_before(&ca)), now).expect("wanted now");
    assert!(
        old.unnamed && !old.running_out && !old.asked && !old.failed,
        "{old:?}"
    );
    assert!(old.only_unnamed());
    let mut asking = Asking::default();
    assert!(asking.tried_now("crt_host", old), "issued anew at once");
    let (chain, _, _) = issued(&ca, &[String::from("host.example")]).expect("issued");
    assert_eq!(
        wanted(&issued_with(chain), now),
        None,
        "the new leaf is not wanted again"
    );
}

/// A leaf of a CA whose certificate names no key of its own is never wanted
/// for the key: a leaf issued anew would come out the same.
#[test]
fn a_leaf_of_a_ca_that_names_no_key_is_never_issued_anew_for_it() {
    let directory = tempfile::tempdir().expect("a directory");
    let Some(ca) = openssl_ca(directory.path(), false) else {
        eprintln!("no openssl here: the operator's CA is not made");
        return;
    };
    let now = SystemTime::now();
    assert_eq!(wanted(&issued_with(signed_before(&ca)), now), None);
    let (chain, _, _) = issued(&ca, &[String::from("host.example")]).expect("issued");
    assert_eq!(wanted(&issued_with(chain), now), None);
}

/// A leaf wanted only as one that names no key of its authority is got anew
/// of a CA issuer alone: one whose issuer left the configuration is passed
/// over, nothing said of it (no failure written on a certificate that
/// serves), and so is any wanted for another reason never.
#[test]
fn a_leaf_wanted_only_for_its_authority_s_key_is_got_anew_of_a_ca_issuer_alone() {
    let ca = the_installer_s_ca();
    let old = wanted(&issued_with(signed_before(&ca)), SystemTime::now()).expect("wanted");
    let by_the_ca = configuration::Issuer::Ca(ca);
    assert!(
        !passed_over(Some(&by_the_ca), old),
        "a CA issuer gets it anew"
    );
    assert!(passed_over(None, old), "an issuer gone: passed over");
    let running_out = Wanted {
        running_out: true,
        ..old
    };
    assert!(
        !passed_over(None, running_out),
        "wanted for more than the key"
    );
}
