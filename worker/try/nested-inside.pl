#!/usr/bin/perl
# A guest of this machine's own on /dev/kvm: a real-mode loop that spins a
# million turns, adds one to a counter in its memory and comes out on an out
# to port 0x80; the counter is printed once a second, as "nest-counter: N".
use strict;
use warnings;
my %io = (CREATE_VM => 0xAE01, MMAP_SIZE => 0xAE04, TSS => 0xAE47, VCPU => 0xAE41,
          MEMORY => 0x4020AE46, RUN => 0xAE80, GET_SREGS => 0x8138AE83,
          SET_SREGS => 0x4138AE84, SET_REGS => 0x4090AE82);
sub fd { my ($fd) = @_; open(my $fh, "+<&=", $fd) or die "fd $fd: $!"; $fh }
open(my $kvm, "+<", "/dev/kvm") or die "/dev/kvm: $!";
my $vm = fd(ioctl($kvm, $io{CREATE_VM}, 0) // die "KVM_CREATE_VM: $!");
ioctl($vm, $io{TSS}, 0xfffbd000) // die "KVM_SET_TSS_ADDR: $!";
my $size = 0x10000;
my $mem = "\0" x ($size + 0x1000);
my $base = unpack("J", pack("p", $mem));
my $off = (0x1000 - ($base & 0xfff)) & 0xfff;
# again: mov ecx, 0x100000; spin: loop spin (on ecx); inc dword [0x500]; out 0x80, al; jmp again: a million turns
# inside the guest between two of its outs, each counted, so that the machine's processor is inside its own guest
# most of the time
my $code = "\x66\xb9\x00\x00\x10\x00\x67\xe2\xfd\x66\xff\x06\x00\x05\xe6\x80\xeb\xee";
substr($mem, $off + 0x1000, length $code) = $code;
ioctl($vm, $io{MEMORY}, pack("LLQQQ", 0, 0, 0, $size, $base + $off)) // die "KVM_SET_USER_MEMORY_REGION: $!";
my $vcpu = fd(ioctl($vm, $io{VCPU}, 0) // die "KVM_CREATE_VCPU: $!");
my $runsize = ioctl($kvm, $io{MMAP_SIZE}, 0) // die "KVM_GET_VCPU_MMAP_SIZE: $!";
my $run = syscall(9, 0, $runsize + 0, 3, 1, fileno($vcpu), 0);
die "mmap: $!" if $run == -1;
my $sregs = "\0" x 312;
ioctl($vcpu, $io{GET_SREGS}, $sregs) // die "KVM_GET_SREGS: $!";
substr($sregs, 0, 8) = pack("Q", 0);
substr($sregs, 12, 2) = pack("S", 0);
ioctl($vcpu, $io{SET_SREGS}, $sregs) // die "KVM_SET_SREGS: $!";
my $regs = "\0" x 144;
substr($regs, 128, 16) = pack("QQ", 0x1000, 2);
ioctl($vcpu, $io{SET_REGS}, $regs) // die "KVM_SET_REGS: $!";
$| = 1;
my $last = 0;
while (1) {
    ioctl($vcpu, $io{RUN}, 0) // die "KVM_RUN: $!";
    my $exit = unpack("L", unpack("P4", pack("J", $run + 8)));
    die "nested-inside: the guest came out for $exit, not an out\n" unless $exit == 2;
    if (time != $last) {
        $last = time;
        printf "nest-counter: %d\n", unpack("L", substr($mem, $off + 0x500, 4));
    }
}
