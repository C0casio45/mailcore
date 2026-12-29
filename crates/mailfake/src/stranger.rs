//! Un serveur TLS dont **personne ne garantit le certificat**.
//!
//! C'est ce que rencontre un client dont quelqu'un détourne la connexion : la poignée de main est
//! correcte, le nom est le bon, et aucune autorité ne connaît le certificat. Il est fabriqué au
//! démarrage — ni clé ni certificat dans le dépôt —, et tout se passe sur le bouclage.
//!
//! Il note ce qui lui parvient **après** la poignée de main. Un client correct n'y met rien.

#![allow(clippy::expect_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// Le nom que porte le certificat, et le seul hôte à demander.
pub const HOST: &str = "localhost";

/// Large : seul un défaut l'épuise.
const PATIENCE: Duration = Duration::from_secs(60);

/// Ce que le serveur a vu d'une connexion.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Seen {
    /// Les lignes reçues en clair, avant la poignée de main.
    pub clear: Vec<String>,
    /// Vrai si le client a accepté le certificat.
    pub accepted: bool,
    /// Les premiers octets reçus dans le tunnel.
    pub tunnel: Vec<u8>,
}

/// Le serveur, pour une connexion.
#[derive(Debug)]
pub struct Stranger {
    port: u16,
    certificate: CertificateDer<'static>,
    served: std::thread::JoinHandle<Seen>,
}

impl Stranger {
    /// Démarre. `clear` se dit avant la poignée de main : la première réponse d'office, les
    /// suivantes après chaque ligne reçue. Vide, c'est du TLS direct. `inside` se dit dans le tunnel.
    ///
    /// # Panics
    ///
    /// Si la machine ne donne ni port, ni aléa : c'est du harnais de test.
    #[must_use]
    pub fn start(clear: &'static [&'static str], inside: &'static str) -> Self {
        let (certificate, key) = certificate();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("versions TLS")
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .expect("le certificat fabriqué doit convenir à rustls");
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("un port local");
        let port = listener.local_addr().expect("l'adresse du port").port();
        let served = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("une connexion");
            serve(stream, config, clear, inside)
        });
        Self {
            port,
            certificate,
            served,
        }
    }

    /// Le port, sur [`HOST`].
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Le certificat, pour qui veut lui faire confiance : le contrôle positif.
    #[must_use]
    pub fn certificate(&self) -> CertificateDer<'static> {
        self.certificate.clone()
    }

    /// Ce que le serveur a vu. Le client doit avoir fermé.
    ///
    /// # Panics
    ///
    /// Si le fil du serveur a paniqué.
    #[must_use]
    pub fn seen(self) -> Seen {
        self.served.join().expect("le serveur a paniqué")
    }
}

fn serve(stream: TcpStream, config: rustls::ServerConfig, clear: &[&str], inside: &str) -> Seen {
    let mut seen = Seen::default();
    let _ = stream.set_read_timeout(Some(PATIENCE));
    let _ = stream.set_write_timeout(Some(PATIENCE));
    // Sans tampon d'avance : ce qui suit la dernière ligne en clair appartient à TLS.
    let mut lines = BufReader::with_capacity(1, stream);
    for (rank, reply) in clear.iter().enumerate() {
        if rank > 0 {
            let mut line = String::new();
            if lines.read_line(&mut line).unwrap_or(0) == 0 {
                return seen;
            }
            seen.clear.push(line.trim_end().to_owned());
        }
        // Une commande étiquetée attend son étiquette.
        let tag = seen.clear.last().and_then(|it| it.split(' ').next());
        let reply = reply.replace("{tag}", tag.unwrap_or_default());
        if lines.get_mut().write_all(reply.as_bytes()).is_err() {
            return seen;
        }
    }
    let mut stream = lines.into_inner();
    let mut session = rustls::ServerConnection::new(Arc::new(config)).expect("une session TLS");
    while session.is_handshaking() {
        if session.complete_io(&mut stream).is_err() {
            return seen;
        }
    }
    seen.accepted = true;
    let mut tunnel = rustls::Stream::new(&mut session, &mut stream);
    if tunnel.write_all(inside.as_bytes()).is_ok() && tunnel.flush().is_ok() {
        let mut heard = [0; 1024];
        let read = tunnel.read(&mut heard).unwrap_or(0);
        seen.tunnel = heard[..read].to_vec();
    }
    seen
}

/// Un certificat X.509 pour [`HOST`], signé par lui-même, et sa clé.
fn certificate() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let random = ring::rand::SystemRandom::new();
    let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random)
        .expect("une clé neuve");
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key.as_ref(), &random)
        .expect("la clé qu'on vient de faire");

    // Les identifiants d'objet, déjà encodés : ecdsa-with-SHA256, id-ecPublicKey, prime256v1,
    // commonName, subjectAltName.
    let signed_with = der(0x30, &[&[6, 8, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 4, 3, 2]]);
    let elliptic: &[u8] = &[6, 7, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 2, 1];
    let curve: &[u8] = &[6, 8, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 3, 1, 7];
    let common_name: &[u8] = &[6, 3, 0x55, 4, 3];
    let alternative: &[u8] = &[6, 3, 0x55, 0x1D, 0x11];

    let name = der(
        0x30,
        &[&der(
            0x31,
            &[&der(0x30, &[common_name, &der(0x0C, &[HOST.as_bytes()])])],
        )],
    );
    let validity = der(
        0x30,
        &[
            &der(0x17, &[b"200101000000Z"]),
            &der(0x17, &[b"491231235959Z"]),
        ],
    );
    let public = der(
        0x30,
        &[
            &der(0x30, &[elliptic, curve]),
            &der(3, &[&[0], pair.public_key().as_ref()]),
        ],
    );
    let names = der(0x30, &[&der(0x82, &[HOST.as_bytes()])]);
    let extensions = der(
        0xA3,
        &[&der(
            0x30,
            &[&der(0x30, &[alternative, &der(4, &[&names])])],
        )],
    );
    let body = der(
        0x30,
        &[
            // Version 3, numéro 1.
            &[0xA0, 3, 2, 1, 2],
            &[2, 1, 1],
            &signed_with,
            &name,
            &validity,
            &name,
            &public,
            &extensions,
        ],
    );
    let signature = pair.sign(&random, &body).expect("une signature");
    let whole = der(
        0x30,
        &[&body, &signed_with, &der(3, &[&[0], signature.as_ref()])],
    );
    (
        CertificateDer::from(whole),
        PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.as_ref().to_vec())),
    )
}

/// Une valeur DER : l'étiquette, la longueur, le contenu.
fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let content = parts.concat();
    let length = u16::try_from(content.len()).expect("un certificat tient en 64 Kio");
    let [high, low] = length.to_be_bytes();
    let mut out = vec![tag];
    match length {
        0..=0x7F => out.push(low),
        0x80..=0xFF => out.extend([0x81, low]),
        _ => out.extend([0x82, high, low]),
    }
    out.extend(content);
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Le contrôle positif de tous les essais de refus : ce certificat n'a **que** le défaut d'être
    /// inconnu. Un certificat mal fabriqué serait refusé pour une autre raison, et ils passeraient.
    #[test]
    fn whoever_trusts_the_certificate_gets_through() {
        let server = Stranger::start(&[], "bonjour\r\n");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(server.certificate()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut session =
            rustls::ClientConnection::new(Arc::new(config), HOST.try_into().unwrap()).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        let mut tunnel = rustls::Stream::new(&mut session, &mut stream);
        let mut heard = [0; 9];
        tunnel.read_exact(&mut heard).unwrap();
        assert_eq!(&heard, b"bonjour\r\n");
        tunnel.write_all(b"secret").unwrap();
        tunnel.flush().unwrap();

        let seen = server.seen();
        assert!(seen.accepted);
        assert_eq!(seen.tunnel, b"secret");
    }
}
