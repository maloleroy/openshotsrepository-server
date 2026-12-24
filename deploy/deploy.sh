#!/usr/bin/env bash
# Run as root on the VPS after uploading a release. Never resets database data.
set -euo pipefail
umask 077

fail() { printf '%s\n' "$*" >&2; exit 1; }
[[ $EUID == 0 ]] || fail 'Run this script with sudo.'
[[ $# == 2 ]] || fail 'Usage: deploy.sh STAGING REVISION-RUN-ATTEMPT'
staging=$(realpath "$1")
release_id=$2
[[ $release_id =~ ^[a-f0-9]{40}-[0-9]+-[0-9]+$ ]] || fail 'Invalid release identifier.'
[[ $(cat "$staging/REVISION") == "${release_id%%-*}" ]] || fail 'Revision mismatch.'
(cd "$staging" && sha256sum --check SHA256SUMS)

# This lock also protects manual invocations, independently of Actions concurrency.
exec 9>/run/lock/osr-deploy.lock
flock -n 9 || fail 'Another OSR deployment is running.'
site=/etc/nginx/sites-available/malo.cs-campus.fr
snippet=/etc/nginx/snippets/osr.conf
unit=/etc/systemd/system/osr.service
container=osr-postgres
volume=osr-postgres-data
image=postgres:18-alpine
label=org.openshotsrepository.service
release=/opt/osr/releases/$release_id
backup=/var/backups/osr/$release_id
keep_dumps=3 # Database dumps to keep, including the one from this deployment.
[[ $(uname -m) == x86_64 ]] || fail 'This release requires an x86_64 VPS.'
[[ -f $site && $(readlink -f /etc/nginx/sites-enabled/malo.cs-campus.fr) == "$site" ]] || fail 'Unexpected nginx site configuration.'
[[ ! -e $release && ! -e $backup ]] || fail 'This release has already been installed; use a new run attempt.'
[[ ! -e /opt/osr/current || -L /opt/osr/current ]] || fail '/opt/osr/current must be a release symlink.'
systemctl is-active --quiet nginx || fail 'nginx is not running.'
nginx -t
for path in /health /d20/; do
    curl --fail --silent --show-error --max-time 15 \
        --resolve malo.cs-campus.fr:443:127.0.0.1 "https://malo.cs-campus.fr$path" >/dev/null
done
docker info >/dev/null
# Allow space for the release, database initialization and backups; never prune Docker.
available_kb=$(df -Pk / | awk 'NR == 2 {print $4}')
(( available_kb >= 524288 )) || fail 'Less than 512 MiB free; free disk space before deploying.'
app_was_active=false
app_was_enabled=false
if systemctl is-active --quiet osr.service; then app_was_active=true; fi
if systemctl is-enabled --quiet osr.service 2>/dev/null; then app_was_enabled=true; fi
if ss -H -lnt | awk '{print $4}' | grep -Eq ':8000$' && ! $app_was_active; then
    fail 'Port 8000 is already used by another service.'
fi

container_exists=false
volume_exists=false
if docker container inspect "$container" >/dev/null 2>&1; then
    container_exists=true
    [[ $(docker inspect -f '{{ index .Config.Labels "org.openshotsrepository.service" }}' "$container") == postgres ]] || fail 'Refusing to adopt an unrelated osr-postgres container.'
    [[ $(docker inspect -f '{{(index (index .HostConfig.PortBindings "5432/tcp") 0).HostIp}}:{{(index (index .HostConfig.PortBindings "5432/tcp") 0).HostPort}}' "$container") == 127.0.0.1:55432 ]] || fail 'Unexpected OSR database port binding.'
    [[ $(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/var/lib/postgresql"}}{{.Name}}{{end}}{{end}}' "$container") == "$volume" ]] || fail 'Unexpected OSR database volume mount.'
fi
if docker volume inspect "$volume" >/dev/null 2>&1; then
    volume_exists=true
    [[ $(docker volume inspect -f '{{ index .Labels "org.openshotsrepository.service" }}' "$volume") == postgres ]] || fail 'Refusing to adopt an unrelated database volume.'
fi
if ! $container_exists && ss -H -lnt | awk '{print $4}' | grep -Eq ':55432$'; then
    fail 'Port 55432 is already used by another service.'
fi

# Validate the proposed include before touching the active site.
install -d -m 700 "$backup"
cp -a "$site" "$backup/site.candidate"
python3 "$staging/deploy/configure_nginx.py" "$backup/site.candidate"
for path in "$site" "$snippet" "$unit"; do
    if [[ -e $path ]]; then cp -a "$path" "$backup/$(basename "$path")"; fi
done
old_release=$(readlink /opt/osr/current || true)
printf '%s\n' "$old_release" > "$backup/previous-release"

app_changed=false
nginx_changed=false
rollback() {
    status=$?
    trap - EXIT
    if (( status == 0 )); then return; fi
    set +e
    printf 'Deployment failed; restoring OSR executable and configuration. Backup: %s\n' "$backup" >&2
    if $nginx_changed; then
        # Preserve edits made by another application's deployment in the meantime.
        if cmp -s "$backup/site.candidate" "$site"; then
            cp -a "$backup/$(basename "$site")" "$site"
        elif ! cmp -s "$backup/$(basename "$site")" "$site"; then
            printf '%s\n' 'nginx site changed concurrently; preserving that edit.' >&2
        fi
        saved="$backup/$(basename "$snippet")"
        if [[ -f $saved ]]; then cp -a "$saved" "$snippet"; else rm -f "$snippet"; fi
        if nginx -t; then systemctl reload nginx; fi
    fi
    if $app_changed; then
        systemctl stop osr.service
        if [[ -n $old_release ]]; then
            ln -sfn "$old_release" /opt/osr/current.rollback
            mv -Tf /opt/osr/current.rollback /opt/osr/current
        else
            rm -f /opt/osr/current
        fi
        if ! $app_was_enabled; then systemctl disable osr.service; fi
        if [[ -f $backup/osr.service ]]; then cp -a "$backup/osr.service" "$unit"; else rm -f "$unit"; fi
        systemctl daemon-reload
        if $app_was_active; then systemctl restart osr.service; fi
    fi
    printf '%s\n' 'Database and credentials retained. Migrations are not automatically reversed; review the saved dump before any database recovery.' >&2
    exit "$status"
}
trap rollback EXIT

install -d -m 700 /etc/osr
if [[ ! -f /etc/osr/server.env && ! -f /etc/osr/postgres.env ]]; then
    if $container_exists || $volume_exists; then fail 'Existing database has no credentials; restore /etc/osr from backup.'; fi
    password=$(openssl rand -hex 32)
    printf 'POSTGRES_USER=osr\nPOSTGRES_DB=osr\nPOSTGRES_PASSWORD=%s\n' "$password" > /etc/osr/postgres.env
    printf 'DATABASE_URL=postgres://osr:%s@127.0.0.1:55432/osr\nOSR_BIND_ADDR=127.0.0.1:8000\nOSR_DB_CONNECTIONS=16\nRUST_LOG=osr_server=info,tower_http=info\n' "$password" > /etc/osr/server.env
    unset password
fi
[[ -f /etc/osr/server.env && -f /etc/osr/postgres.env ]] || fail 'Incomplete OSR credentials; restore the missing environment file.'
chown root:root /etc/osr/server.env /etc/osr/postgres.env
chmod 600 /etc/osr/server.env /etc/osr/postgres.env
cp -a /etc/osr/server.env /etc/osr/postgres.env "$backup/"

if ! $container_exists; then
    if ! $volume_exists; then docker volume create --label "$label=postgres" "$volume" >/dev/null; fi
    # PG18 stores versioned data under /var/lib/postgresql. This is a separate
    # container/volume from d20, reusing only its already-cached image layers.
    docker run -d --name "$container" --label "$label=postgres" \
        --restart unless-stopped --env-file /etc/osr/postgres.env \
        --publish 127.0.0.1:55432:5432 \
        --mount "type=volume,src=$volume,dst=/var/lib/postgresql" \
        --log-opt max-size=10m --log-opt max-file=3 "$image" >/dev/null
else
    docker start "$container" >/dev/null
fi
for attempt in {1..60}; do
    if docker exec "$container" pg_isready -q -U osr -d osr; then break; fi
    (( attempt < 60 )) || fail 'OSR PostgreSQL did not become ready.'
    sleep 2
done
database_kb=$(docker exec "$container" psql -U osr -d osr -Atc "SELECT pg_database_size(current_database()) / 1024")
available_kb=$(df -Pk /var/backups/osr | awk 'NR == 2 {print $4}')
(( available_kb >= database_kb + 262144 )) || fail 'Insufficient space for a database backup and release.'
# A consistent database dump is taken before OSR runs its embedded migrations.
docker exec "$container" pg_dump -U osr -d osr --format=custom > "$backup/osr.dump"
docker exec -i "$container" pg_restore --list < "$backup/osr.dump" >/dev/null

if ! id osr >/dev/null 2>&1; then
    useradd --system --user-group --home-dir /nonexistent --shell /usr/sbin/nologin osr
fi
install -d -m 755 /opt/osr /opt/osr/releases "$release" "$release/bin"
install -m 755 "$staging/bin/osr-server" "$release/bin/osr-server"
install -m 644 "$staging/REVISION" "$release/REVISION"
# Abort on missing runtime libraries before restarting anything.
ldd "$release/bin/osr-server" > "$backup/ldd.txt"
if grep -q 'not found' "$backup/ldd.txt"; then fail 'Release has missing runtime libraries.'; fi
app_changed=true
install -m 644 "$staging/deploy/osr.service" "$unit"
ln -sfn "$release" /opt/osr/current.next
mv -Tf /opt/osr/current.next /opt/osr/current
systemctl daemon-reload
systemctl enable osr.service
systemctl restart osr.service
curl --fail --silent --show-error --max-time 10 --retry 30 --retry-delay 2 --retry-connrefused http://127.0.0.1:8000/health

if ! cmp -s "$staging/deploy/osr.nginx.conf" "$snippet" || ! cmp -s "$backup/site.candidate" "$site"; then
    cmp -s "$backup/$(basename "$site")" "$site" || fail 'nginx site changed during deployment; retry with the current configuration.'
    nginx_changed=true
    install -m 644 "$staging/deploy/osr.nginx.conf" "$snippet.osr-next"
    mv -Tf "$snippet.osr-next" "$snippet"
    # Replace atomically, preserving its owner/mode and the enabled symlink.
    cp -a "$backup/site.candidate" "$site.osr-next"
    mv -Tf "$site.osr-next" "$site"
    nginx -t
    systemctl reload nginx
fi
curl --fail --silent --show-error --max-time 15 --retry 5 --retry-delay 2 \
    --resolve malo.cs-campus.fr:443:127.0.0.1 https://malo.cs-campus.fr/osr/health
curl --fail --silent --show-error --max-time 15 \
    --resolve malo.cs-campus.fr:443:127.0.0.1 https://malo.cs-campus.fr/osr/
for path in /health /d20/; do
    curl --fail --silent --show-error --max-time 15 \
        --resolve malo.cs-campus.fr:443:127.0.0.1 "https://malo.cs-campus.fr$path" >/dev/null
done
# Dumps are the only large backup files. Keep the newest ones, and never touch
# manual dumps or the saved configuration. A failure here must not roll back a
# deployment that has already passed its checks.
prune_dumps() {
    find "$(dirname "$backup")" -mindepth 2 -maxdepth 2 -type f -name osr.dump -printf '%T@ %p\0' |
        sort -zrn | tail -zn "+$((keep_dumps + 1))" | cut -zd' ' -f2- | xargs -0r rm -f --
}
if ! prune_dumps; then
    printf '%s\n' 'Warning: old database dumps could not be pruned; check free disk space.' >&2
fi
printf '\nOSR deployed: %s\nBackup retained: %s\n' "$release_id" "$backup"
