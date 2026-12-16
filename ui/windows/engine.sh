#!/bin/sh
# Runs forge as the user forge, in a cgroup it may divide, so that CPU and memory limits work. Started as root.
cg=/sys/fs/cgroup/forge-engine
if [ ! -d $cg/main ] && mkdir -p $cg/main 2>/dev/null; then
    echo '+cpu +memory +pids' > /sys/fs/cgroup/cgroup.subtree_control
    echo '+cpu +memory +pids' > $cg/cgroup.subtree_control
    chown forge $cg $cg/cgroup.procs $cg/cgroup.subtree_control $cg/main $cg/main/cgroup.procs
fi 2>/dev/null
echo $$ 2>/dev/null > $cg/main/cgroup.procs
export HOME=/home/forge USER=forge
exec setpriv --reuid forge --regid forge --init-groups /usr/local/bin/forge "$@"
