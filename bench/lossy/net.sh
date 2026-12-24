#!/bin/sh
# A lossy link between two machines that don't exist: host -- router -- viewer, each its own
# network namespace. Run it inside `unshare -Urnm`; it never sees the real network.
#   net.sh up | net.sh loss <percent> <delay ms each way> <rate> <queue, packets> <seed> [burst]
# Loss is applied by the router, both ways, to TCP and UDP alike. gso_max_segs 1 makes the
# kernel cut packets to MTU size before they get there: else netem drops 64 KB at a time.
set -e
case $1 in
up)
	mount -t tmpfs none /run
	mkdir -p /run/netns
	for n in host router viewer; do
		ip netns add $n
		ip -n $n link set lo up
	done
	side() { # name subnet
		ip -n "$1" link add eth0 mtu 1500 type veth peer name "to-$1" netns router mtu 1500
		ip -n "$1" link set eth0 gso_max_segs 1 up
		ip -n router link set "to-$1" gso_max_segs 1 up
		ip -n router addr add "10.77.$2.1/24" dev "to-$1"
		ip -n "$1" addr add "10.77.$2.2/24" dev eth0
		ip -n "$1" route add default via "10.77.$2.1"
	}
	side host 1
	side viewer 2
	ip netns exec router sysctl -qw net.ipv4.ip_forward=1
	;;
loss)
	for to in viewer host; do
		loss="loss random $2%"
		# The same average, in runs of 5 packets on average (Gilbert-Elliott).
		[ -z "$7" ] || loss=$(awk -v l="$2" 'BEGIN { r = 20; printf "loss gemodel %.4f%% %d%%", l * r / (100 - l), r }')
		[ "$2" != 0 ] || loss=
		ip netns exec router tc qdisc replace dev "to-$to" root netem \
			limit "$5" delay "$3ms" $loss rate "$4" seed "$6"
	done
	;;
esac
