# Uses the display and the input devices of a VM without any library.
# Prints a line for each step; the host answers on standard input.
use strict;
use Fcntl;
use Socket;
$| = 1;
my ($SIZE, $W, $H) = (0, 64, 48);

# Numbers of ioctl calls: read and write, size, type, number
sub iowr { 3 << 30 | $_[2] << 16 | ord($_[0]) << 8 | $_[1] }
sub ior { 2 << 30 | $_[2] << 16 | ord($_[0]) << 8 | $_[1] }
sub drm {
    my ($fd, $nr, $arg) = @_;
    ioctl($fd, iowr('d', $nr, length $arg), $arg) or die "ioctl $nr: $!\n";
    $arg;
}
sub fails {
    my ($error, $fd, $nr, $arg) = @_;
    eval { drm($fd, $nr, $arg); 1 } and die "ioctl $nr must fail\n";
    $! == $error or die "ioctl $nr: $! instead of error $error\n";
}
# The list at the pointer `at` of a structure, whose length is at `count`
sub list {
    my ($fd, $nr, $arg, $at, $count, $size) = @_;
    my $n = unpack "x$count L", drm($fd, $nr, $arg);
    my $room = "\0" x ($n * $size);
    substr($arg, $at, 8) = pack 'P', $room;
    substr($arg, $count, 4) = pack 'L', $n;
    drm($fd, $nr, $arg);
    return $room;
}
sub step { print "@_\n" }

sysopen my $card, '/dev/dri/card0', O_RDWR or die "card0: $!";
my $name = "\0" x 16;
my $v = drm($card, 0, pack('L4 Q P Q4', 0, 0, 0, 0, 16, $name, (0) x 4));
step 'driver', substr($name, 0, unpack 'x16 Q', $v);
step 'dumb', (unpack 'Q2', drm($card, 0x0c, pack 'Q2', 1, 0))[1];

my $resources = "\0" x 64;
my ($crtc) = unpack 'L', list($card, 0xa0, $resources, 8, 36, 4);
my ($connector) = unpack 'L', list($card, 0xa0, $resources, 16, 40, 4);
my $mode = substr list($card, 0xa7, pack('x48 L x28', $connector), 8, 32, 68), 0, 68;
step 'mode', unpack 'x36 Z*', $mode;
my ($w, $h) = unpack 'x4 S x8 S', $mode;

# A picture that fills the screen
sub buffer {
    my ($handle, $pitch, $size) = unpack 'x16 L2 Q', drm($card, 0xb2, pack 'L4 L2 Q', $h, $w, 32, 0, 0, 0, 0);
    my $offset = unpack 'x8 Q', drm($card, 0xb3, pack 'L2 Q', $handle, 0, 0);
    my $at = syscall 222, 0, $size, 3, 1, fileno $card, $offset;
    $at > 0 or die "mmap: $!";
    my $id = unpack 'L', drm($card, 0xae, pack 'L7', 0, $w, $h, $pitch, 32, 24, $handle);
    return { handle => $handle, pitch => $pitch, size => $size, at => $at, id => $id };
}
# Write to memory, through a pipe.
sub poke {
    my ($at, $data) = @_;
    pipe my $r, my $w;
    syswrite $w, $data;
    syscall(63, fileno $r, $at, length $data) == length $data or die "poke: $!";
}
my ($a, $b) = (buffer(), buffer());
poke($a->{at} + $_ * $a->{pitch}, pack('L', 0x112233) x $w) for 0 .. $h - 1;
drm($card, 0xa2, pack('P L2 L5', pack('L', $connector), 1, $crtc, $a->{id}, 0, 0, 0, 1) . $mode);
step 'shown';
<STDIN>;

# Another one, with an event once it is there
poke($b->{at}, pack 'L', 0xabcdef);
drm($card, 0xb0, pack 'L4 Q', $crtc, $b->{id}, 1, 0, 4711);
fails(16, $card, 0xb0, pack 'L4 Q', $crtc, $a->{id}, 1, 0, 0);
vec(my $set = '', fileno $card, 1) = 1;
select($set, undef, undef, 1) == 1 or die 'no event';
sysread $card, my $event, 1024;
step 'flip', unpack 'L2 Q', $event;
<STDIN>;
# Only a part of it
poke($b->{at} + 10 * $b->{pitch} + 20 * 4, pack 'L', 0x00ff00);
drm($card, 0xb1, pack 'L4 P', $b->{id}, 0, 0, 1, pack 'S4', 20, 10, 24, 12);
step 'dirty';
<STDIN>;

# The mouse pointer: image, then place
my ($image) = unpack 'x16 L', drm($card, 0xb2, pack 'L4 L2 Q', 64, 64, 32, 0, 0, 0, 0);
my $at = syscall 222, 0, 16384, 3, 1, fileno $card, unpack 'x8 Q', drm($card, 0xb3, pack 'L2 Q', $image, 0, 0);
poke($at, pack 'L', 0x80800000);
drm($card, 0xa3, pack 'L2 l2 L3', 1, $crtc, 0, 0, 64, 64, $image);
drm($card, 0xa3, pack 'L2 l2 L3', 2, $crtc, -3, 70, 0, 0, 0);
step 'pointer';
<STDIN>;

# Share the memory of a buffer.
my $fd = unpack 'x8 l', drm($card, 0x2d, pack 'L2 l', $a->{handle}, 02000002, -1);
step 'shared', unpack('L', drm($card, 0x2e, pack 'L2 l', 0, 0, $fd)) == $a->{handle} ? 'same' : 'other';

# Atomic commits
fails(22, $card, 0xbc, pack 'L2 Q6', 0x100, 0, (0) x 6);
drm($card, 0x0d, pack 'Q2', 3, 1);
my ($plane) = unpack 'L', list($card, 0xb5, "\0" x 16, 0, 8, 4);
my %prop = map { unpack('x24 Z32', drm($card, 0xaa, pack 'x16 L x44', $_)), $_ } unpack 'L*', list($card, 0xb9, pack('x20 L x8', $plane), 0, 16, 4);
my ($objects, $count) = (pack('L', $plane), pack 'L', 1);
my ($props, $values) = (pack('L', $prop{FB_ID}), pack 'Q', $a->{id});
drm($card, 0xbc, pack 'L2 PPPP Q2', 0x100, 1, $objects, $count, $props, $values, 0, 0);
drm($card, 0xbc, pack 'L2 PPPP Q2', 0x201, 1, $objects, $count, $props, $values, 0, 4712);
sysread $card, $event, 1024;
step 'atomic', unpack 'L2 Q', $event;
$values = pack 'Q', 99999;
fails(22, $card, 0xbc, pack 'L2 PPPP Q2', 0x100, 1, $objects, $count, $props, $values, 0, 0);

# Who is not the master must not change the picture.
sysopen my $other, '/dev/dri/card0', O_RDWR or die;
fails(13, $other, 0xb0, pack 'L4 Q', $crtc, $a->{id}, 0, 0, 0);
sysopen my $render, '/dev/dri/renderD128', O_RDWR or die;
fails(13, $render, 0xa0, $resources);

# Another size
socket my $news, 16, SOCK_RAW, 15 or die "netlink: $!";
bind $news, pack 'S2 L2', 16, 0, 0, 1 or die "bind: $!";
step 'listening';
recv $news, my $text, 4096, 0;
step 'change', join ' ', grep /^(ACTION|HOTPLUG|DEVNAME)=/, split /\0/, $text;
step 'mode', unpack 'x36 Z*', substr list($card, 0xa7, pack('x48 L x28', $connector), 8, 32, 68), 0, 68;

# Keyboard and pointer
for my $i (0, 1) {
    sysopen my $in, "/dev/input/event$i", O_RDONLY or die "event$i: $!";
    my $name = "\0" x 64;
    ioctl $in, ior('E', 6, 64), $name or die;
    step 'input', unpack 'Z*', $name;
    my $types = "\0" x 4;
    ioctl $in, ior('E', 0x20, 4), $types or die;
    step 'types', join ' ', grep { vec $types, $_, 1 } 0 .. 31;
    sysread $in, my $events, 24 * 64;
    step 'events', join ' ', map { join ':', unpack 'x16 S2 l', $_ } unpack '(a24)*', $events;
}

# Send an open file to somebody else.
socketpair my $x, my $y, AF_UNIX, SOCK_STREAM, 0 or die;
open my $file, '<', '/etc/hostname';
my $data = 'hello';
my $iov = pack 'P Q', $data, 5;
my $control = pack 'Q L2 L x4', 20, 1, 1, fileno $file;
my $message = pack 'Q2 P Q P Q2', 0, 0, $iov, 1, $control, 24, 0;
syscall(211, fileno $x, $message, 0) == 5 or die "sendmsg: $!";
syswrite $x, 'more';
($data, $control) = ("\0" x 16, "\0" x 24);
($iov, $message) = (pack('P Q', $data, 16), '');
$iov = pack 'P Q', $data, 16;
$message = pack 'Q2 P Q P Q2', 0, 0, $iov, 1, $control, 24, 0;
my $n = syscall 212, fileno $y, $message, 0;
open my $copy, '<&=', unpack 'x16 L', $control;
step 'passed', substr($data, 0, $n), scalar(<$copy>) =~ s/\n//r;
# Turns the screen off
close $card;
step 'end';
<STDIN>;
