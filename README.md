# mailcore

Un client mail natif, rapide et AI-native, écrit en Rust.

> Statut : utilisable au quotidien par son auteur, sous Windows. Ni installeur, ni version publiée :
> il se compile depuis les sources. Lecture, recherche, envoi, rangement et filtres marchent sur de
> vrais comptes IMAP ; ce qui a été mesuré, et ce qui a échoué, est dans `docs/PHASE-1.md` à
> `docs/PHASE-4.md`.

## Pourquoi

Les clients mail existants stockent un fichier plat par dossier. Sur un compte Gmail
réel, ça veut dire que le même message est stocké jusqu'à quatre fois — dans `INBOX`,
`Tous les messages`, `Messages envoyés` et `Important` — et que compacter un dossier
signifie réécrire un fichier de plusieurs gigaoctets en synchrone.

mailcore traite un message comme une donnée immuable adressée par son contenu. Les
dossiers et labels sont des références. La duplication devient impossible par
construction, et le compactage n'existe plus.

Voir [`docs/VISION.md`](docs/VISION.md).

## Architecture

Le cœur est une bibliothèque sans dépendance à un toolkit UI ni à un client réseau.
Voir [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

## Licence

MIT OR Apache-2.0, comme le déclare `Cargo.toml`.
