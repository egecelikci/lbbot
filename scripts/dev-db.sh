#!/bin/sh
# Local development Postgres, using Apple container. Usage: scripts/dev-db.sh [start|stop]
set -e
case "${1:-start}" in
  start)
    container run -d --rm --name lbbot-db -p 127.0.0.1:55432:5432 \
      -e POSTGRES_PASSWORD=dev -e POSTGRES_DB=lbbot postgres:17-alpine >/dev/null
    attempts=0
    until container exec lbbot-db pg_isready -U postgres >/dev/null 2>&1; do
      attempts=$((attempts + 1))
      if [ "$attempts" -ge 60 ]; then
        echo "Postgres did not become ready in time" >&2
        exit 1
      fi
      sleep 1
    done
    echo "DATABASE_URL=postgres://postgres:dev@127.0.0.1:55432/lbbot"
    ;;
  stop) container stop lbbot-db ;;
  *)
    echo "Usage: scripts/dev-db.sh [start|stop]" >&2
    exit 1
    ;;
esac
