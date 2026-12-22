#!/bin/sh
# Stand-in for a program the watcher calls, linked under that program's name on a
# temporary PATH. It appends its name and arguments to $FAKE_DIR/calls (each ended by
# NUL, a call by GS NUL), keeps the state of units in $FAKE_DIR/unit-<name> and then
# runs $FAKE_DIR/<name>.body when a test has put one there.
name=${0##*/}
record=$FAKE_DIR/call.$$
printf '%s\0' "$name" "$@" >"$record"
printf '\035\0' >>"$record"
cat "$record" >>"$FAKE_DIR/calls"
rm "$record"

unit= verb= last=
for word in "$@"; do
    case $word in
    --unit=*) unit=${word#--unit=} ;;
    is-active | stop) verb=$word ;;
    esac
    last=$word
done
case $name:$verb in
systemd-run:*)
    printf active >"$FAKE_DIR/unit-$unit"
    ;;
systemctl:is-active)
    if [ -f "$FAKE_DIR/unit-$last" ]; then
        cat "$FAKE_DIR/unit-$last"
        echo
    else
        echo inactive
    fi
    ;;
systemctl:stop)
    printf inactive >"$FAKE_DIR/unit-$last"
    ;;
esac

if [ -f "$FAKE_DIR/$name.body" ]; then
    . "$FAKE_DIR/$name.body"
fi
