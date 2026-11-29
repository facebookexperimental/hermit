# Copyright (c) Meta Platforms, Inc. and affiliates.
# All rights reserved.
#
# This source code is licensed under the BSD-style license found in the
# LICENSE file in the root directory of this source tree.

# A bounded subset of the Musl build, for the per-diff test
# (test_build_musl.sh with MUSL_SUBSET_MAKEFILE set). The full build, all of
# libc, runs in the nightly tier.
#
# Read after Musl's own Makefile:
#
#   make -f Makefile -f musl_subset.make -j subset
#
# so every object below is built by Musl's own pattern rules, with the same
# target-specific flags as in the full build. The subset keeps every kind of
# step the full build runs:
#   - the generated headers: sed, cp, and printf with a nested sh;
#   - C and assembly compiles, in the static (.o) and PIC (.lo) flavours,
#     including the -O3, memops and no-stack-protector variants;
#   - the five crt objects and their copies;
#   - the empty archives, and the musl-gcc tool and its specs;
#   - one archive (rm, ar, ranlib) and one shared link, with Musl's own link
#     flags.
# The sources are closed under symbol references, because those link flags
# include -Wl,--no-undefined.
#
# Changing SUBSET_SRCS below or the Musl tarball means re-running the
# parity gates (make classes, native tree, Hermit syscall/tree histograms):
# nothing in the test itself protects class coverage.

SUBSET_SRCS = \
	src/ctype/isalpha src/ctype/isdigit src/ctype/isspace src/ctype/isupper \
	src/ctype/tolower src/ctype/toupper \
	src/env/__stack_chk_fail \
	src/errno/__errno_location \
	src/exit/_Exit \
	src/internal/libc src/internal/syscall_ret src/internal/version \
	src/setjmp/$(ARCH)/longjmp src/setjmp/$(ARCH)/setjmp \
	src/string/bcmp src/string/bzero src/string/memchr src/string/memcmp \
	src/string/mempcpy src/string/memrchr src/string/stpcpy src/string/strchr \
	src/string/strchrnul src/string/strcmp src/string/strcpy \
	src/string/strcspn src/string/strlen src/string/strncmp \
	src/string/strnlen src/string/strrchr src/string/strspn \
	src/string/$(ARCH)/memcpy src/string/$(ARCH)/memmove \
	src/string/$(ARCH)/memset \
	src/thread/$(ARCH)/__set_thread_area \
	src/unistd/getpid src/unistd/getppid src/unistd/getuid

SUBSET_AOBJS = $(SUBSET_SRCS:%=obj/%.o)
SUBSET_LOBJS = $(SUBSET_AOBJS:.o=.lo)

# Fail closed: every listed source must be an object of the full build, so a
# misspelt or arch-replaced name stops the build instead of shrinking it.
SUBSET_MISSING = $(filter-out $(AOBJS),$(SUBSET_AOBJS))
ifneq ($(SUBSET_MISSING),)
$(error musl_subset.make: not objects of the full build: $(SUBSET_MISSING))
endif

lib/libsubset.a lib/libsubset.so: | $(OBJ_DIRS)

# As lib/libc.a in Musl's Makefile.
lib/libsubset.a: $(SUBSET_AOBJS)
	rm -f $@
	$(AR) rc $@ $(SUBSET_AOBJS)
	$(RANLIB) $@

# As lib/libc.so in Musl's Makefile, including its -Wl,-e,_dlstart flag,
# so the final step takes the same gcc/collect2/ld path with the same link
# flags; only the subset's existing objects and the subset output name
# differ. No ldso objects are linked, so ld warns "cannot find entry
# symbol _dlstart; defaulting to 0000000000001000": the subset .so has no
# real entry point and is never executed, only linked.
lib/libsubset.so: $(SUBSET_LOBJS)
	$(CC) $(CFLAGS_ALL) $(LDFLAGS_ALL) -nostdlib -shared \
	-Wl,-e,_dlstart -o $@ $(SUBSET_LOBJS) $(LIBCC)

# Dedicated tiny probe guest (one added compile unit): it exists because
# the full build's only mremap comes from ld's final libc.so link, which
# the subset cannot include within 10x. It maps 163,840 bytes, touches
# the pages, then calls mremap directly to 323,584 bytes with
# MREMAP_MAYMOVE (no exact size match to the full link's call is
# claimed; the evidence records counts only), touches the new pages,
# and exits 0. The stamp rule runs it as part of the subset
# target, so both native and Hermit subset builds execute it; the
# stamp is the probe's redirected stdout, so no extra tool is used.
MREMAP_PROBE_SRC := $(dir $(lastword $(MAKEFILE_LIST)))mremap_probe.c

obj/mremap_probe.o: $(MREMAP_PROBE_SRC) | $(OBJ_DIRS)
	$(CC) -O2 -Wall -Wextra -Werror -c -o $@ $<

obj/mremap_probe: obj/mremap_probe.o
	$(CC) -o $@ $<

obj/mremap_probe.stamp: obj/mremap_probe
	./obj/mremap_probe > $@

subset: $(CRT_LIBS) lib/libsubset.a lib/libsubset.so obj/mremap_probe.stamp $(EMPTY_LIBS) \
	$(TOOL_LIBS) $(ALL_TOOLS)

.PHONY: subset
