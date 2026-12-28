# Runs on the broker's machine at Fly.io, as its administrator.
#
#   sh start.sh          keep the broker's command running
#   sh start.sh BASE64   run another command line as the broker does
#
# Either runs as a user of its own, with only the volume to write to. This script itself has to be the
# administrator, because Fly.io gives the volume to that one. It runs nothing that was downloaded, and
# what it starts cannot become the administrator again.
set -u
umask 077
user=10001
home=/data/home
mkdir -p "$home" || exit 1
chown "$user:$user" "$home" && chmod 700 "$home" || exit 1
if [ $# -gt 0 ]; then
    command=$(printf %s "$1" | base64 -d) || exit 126
    [ -n "$command" ] || exit 126
else
    command=$(cat /broker/command) || exit 1
fi
exec setpriv --reuid="$user" --regid="$user" --clear-groups --no-new-privs \
    --inh-caps=-all --bounding-set=-all \
    env -i PATH=/usr/local/bin:/usr/bin:/bin LANG=C.UTF-8 TERM="${TERM:-dumb}" \
    HOME="$home" FILES=/broker/files sh -c "$command"
