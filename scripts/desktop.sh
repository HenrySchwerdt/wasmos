#!/bin/sh
# Shows the desktop on standard input and output (VNC), and starts it if needed.
# Runs in the guest as /usr/local/bin/desktop.
export DISPLAY=:0 HOME="${HOME:-/root}"
screen=/run/desktop
if ! kill -0 "$(cat $screen.pid 2>/dev/null)" 2>/dev/null; then
  rm -f $screen /tmp/.X0-lock /tmp/.X11-unix/X0
  # No network port; access control by the permissions of the socket.
  setsid Xvnc :0 -rfbport -1 -rfbunixpath $screen -rfbunixmode 0600 -SecurityTypes None \
    -nolisten tcp -geometry "${1:-1024x700}" -depth 24 -FrameRate 30 >/var/log/desktop.log 2>&1 </dev/null &
  echo $! >$screen.pid
  while [ ! -S $screen ] || [ ! -S /tmp/.X11-unix/X0 ]; do
    kill -0 $! 2>/dev/null || { cat /var/log/desktop.log >&2; exit 1; }
    sleep 0.02
  done
  cd
  setsid jwm >>/var/log/desktop.log 2>&1 </dev/null &
  setsid xterm -fa Monospace -fs 11 -bg '#16130f' -fg '#ece4d8' >>/var/log/desktop.log 2>&1 </dev/null &
fi
exec perl -e '
  use IO::Socket::UNIX;
  my $s = IO::Socket::UNIX->new(Peer => $ARGV[0]) or die "no desktop: $!\n";
  sub copy {
    my ($from, $to) = @_;
    while (sysread($from, my $b, 1 << 18)) {
      for (my $o = 0; $o < length $b;) { $o += syswrite($to, $b, length($b) - $o, $o) // exit }
    }
  }
  my $p = fork;
  if ($p) { copy(*STDIN, $s); kill 15, $p } else { copy($s, *STDOUT); kill 15, getppid }
' $screen
