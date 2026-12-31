! Bridge between main.c and the unmodified WSJT-X routines.
! It replaces jt9.f90/jt9a.f90, whose live mode needs Qt shared memory.

subroutine ws_init(tmp, ntmp) bind(C, name='ws_init')
  use, intrinsic :: iso_c_binding
  use prog_args, only: temp_dir, data_dir, lquiet
  use FFTW3
  integer(c_int), value :: ntmp
  character(kind=c_char), intent(in) :: tmp(ntmp)
  common/patience/npatience,nthreads
  integer(c_int) :: iret
  integer :: i

  temp_dir = ' '
  do i = 1, min(ntmp, len(temp_dir))
     temp_dir(i:i) = tmp(i)
  end do
  data_dir = temp_dir
  lquiet = .true.                       ! main.c marks the end of each reply
  npatience = 1
  nthreads = 1
  iret = fftwf_init_threads()
  call fftwf_plan_with_nthreads(1)
end subroutine ws_init

! opts: 1 mode (8=FT8, 5=FT4)  2 utc hhmmss   3 nzhsym    4 rx freq   5 tx freq
!       6 lowest freq          7 highest freq 8 depth     9 QSO progress
!      10 AP on                11 contest     12 AP width 13 data from disk
subroutine ws_decode(opts, mycall, mygrid, hiscall, hisgrid, samples, ns) &
     bind(C, name='ws_decode')
  include 'jt9com.f90'
  integer(c_int), intent(in) :: opts(13)
  character(kind=c_char), intent(in) :: mycall(12), mygrid(6), hiscall(12), hisgrid(6)
  integer(c_int), value :: ns
  integer(c_short), intent(in) :: samples(ns)
  type(params_block), save :: p
  real, allocatable, save :: ss(:,:)
  integer*2, allocatable, save :: id2(:)
  integer*1 :: zeros(storage_size(p)/8)
  integer :: n

  if (.not. allocated(ss)) then
     allocate(ss(184,NSMAX), id2(NMAX))
     ss = 0.
  end if
  n = min(ns, NMAX)
  id2 = 0
  id2(1:n) = samples(1:n)               ! the decoder may modify its copy

  zeros = 0
  p = transfer(zeros, p)
  p%nmode = opts(1)
  p%ntxmode = opts(1)
  p%ntr = 15
  if (opts(1) .eq. 5) p%ntr = 7
  p%nutc = opts(2)
  p%nzhsym = opts(3)
  p%nfqso = opts(4)
  p%nftx = opts(5)
  p%nfa = opts(6)
  p%nfsplit = opts(6)
  p%nfb = opts(7)
  p%ndepth = opts(8)
  p%nQSOProgress = opts(9)
  p%lft8apon = opts(10) .ne. 0
  p%nexp_decode = opts(11)
  p%napwid = opts(12)
  p%ndiskdat = opts(13) .ne. 0
  p%newdat = .true.
  p%npts8 = 74736
  p%ntol = 20
  p%kin = 64800
  p%dttol = 3.
  p%n2pass = 2
  p%nranera = 6
  p%mycall = mycall
  p%mybcall = mycall
  p%mygrid = mygrid
  p%hiscall = hiscall
  p%hisbcall = hiscall
  p%hisgrid = hisgrid
  p%b_even_seq = mod(opts(2), 10) .eq. 0

  call multimode_decoder(ss, id2, p, 12000)
  flush(6)
end subroutine ws_decode

! Turn a message into tones. Returns the number of tones, or 0 if it can't be sent.
! sent is the message as other stations will decode it.
function ws_encode(mode, text, sent, tones) bind(C, name='ws_encode') result(n)
  use, intrinsic :: iso_c_binding
  integer(c_int), value :: mode
  character(kind=c_char), intent(in) :: text(37)
  character(kind=c_char), intent(out) :: sent(37)
  integer(c_int), intent(out) :: tones(162)
  integer(c_int) :: n
  character(len=37) :: msg, msgsent
  character(len=22) :: wmsg, wsent
  integer*1 :: bits(77)
  integer :: i, i3, n3

  msg = transfer(text, msg)
  msgsent = ' '
  tones = 0
  n = 0
  select case (mode)
  case (8)
     call genft8(msg, i3, n3, msgsent, bits, tones)
     n = 79
  case (5)
     call genft4(msg, 0, msgsent, bits, tones)
     n = 103
  case (2)
     wmsg = msg(1:22)
     call genwspr(wmsg, wsent, tones)
     msgsent = wsent
     n = 162
  end select
  if (index(msgsent, '*** bad message') .gt. 0) n = 0
  do i = 1, 37
     sent(i) = msgsent(i:i)
  end do
end function ws_encode
