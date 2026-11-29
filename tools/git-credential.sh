#!/usr/bin/env bash
# git's credential helper in a box (its system gitconfig names it): answers
# `get` with the token of the host git asks for, which bento put in
# /var/run/bento-git/<host> at boot. A host without a token gets no answer.
[ "${1:-}" = get ] || exit 0
host=
while IFS='=' read -r key value; do
  [ "$key" = host ] && host=$value
done
case $host in "" | */* | .*) exit 0 ;; esac
[ -f "/var/run/bento-git/$host" ] || exit 0
printf 'password=%s\n' "$(cat "/var/run/bento-git/$host")"
