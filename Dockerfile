# Le démon mailcore, pour la machine dédiée.
#
# Ce conteneur sert l'API et MCP en HTTP. Il n'**importe** pas : le profil Thunderbird vit sur le
# poste de travail, pas ici. Le store lui est monté en volume.
#
# Construire :  docker build -t mailcore .
# Lancer     :  docker compose up -d      (voir compose.yaml)

# ---------------------------------------------------------------- compilation

FROM rust:1.96-slim-bookworm AS build

# SQLite, zstd et Oniguruma sont compilés depuis leurs sources : il faut un compilateur C. Pas
# d'OpenSSL, `rustls` s'en passe.
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Le dépôt entier, et pas les manifestes un par un : cargo exige celui de **chaque** membre du
# workspace, et une liste recopiée ici s'était périmée sans que rien ne le dise. Ce qui évite de tout
# recompiler est le cache de compilation, pas l'ordre des couches. `.dockerignore` retient ce qui
# n'a rien à faire dans une image.
COPY . .

# Vide : autant de compilations de front que de processeurs.
ARG CARGO_BUILD_JOBS
# Le binaire est recopié dans la même instruction : `target` est un cache, pas une couche.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    if [ -z "$CARGO_BUILD_JOBS" ]; then unset CARGO_BUILD_JOBS; fi; \
    cargo build --release --locked --package maild \
    && cp target/release/maild /usr/local/bin/maild

# ---------------------------------------------------------------- exécution

FROM debian:bookworm-slim

# Les autorités de certification : le démon vérifie les serveurs de courrier avec celles du système,
# et l'image de base n'en a aucune.
#
# Un utilisateur sans privilèges : le conteneur n'a besoin que du store.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 mailcore \
    && useradd --system --uid 10001 --gid mailcore --no-create-home mailcore \
    && mkdir -p /store \
    && chown mailcore:mailcore /store

COPY --from=build /usr/local/bin/maild /usr/local/bin/maild

USER mailcore
WORKDIR /store
VOLUME ["/store"]

ENV MAILCORE_STORE=/store
EXPOSE 7847

# Lancée telle quelle, l'image **refuse de démarrer** : `0.0.0.0` sans TLS doit être assumé par qui
# publie le port. C'est `compose.yaml` qui ajoute `--insecure-no-tls`, à côté de la publication sur
# le bouclage de l'hôte. Le jeton est obligatoire dans tous les cas (critère 10 de docs/PHASE-1.md).
ENTRYPOINT ["maild"]
CMD ["http", "--listen", "0.0.0.0:7847"]
