/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

// Dedicated tiny mremap probe for the bounded Musl subset build: the
// full build's only mremap comes from ld's final lib/libc.so link,
// which the subset cannot include within its ratio bound, so this
// probe issues a direct mremap by construction (it does not depend
// on any allocator threshold; no exact size match to the full
// link's call is claimed) when the subset target
// runs it. It is one added compile unit and one added process.
#define _GNU_SOURCE
#include <stddef.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

static void touch_pages(volatile unsigned char *p, size_t len)
{
	for (size_t i = 0; i < len; i += 4096)
		p[i] = 1;
	p[len - 1] = 1;
}

int main(void)
{
	const size_t old_len = 163840;
	const size_t new_len = 323584;
	void *p = mmap(NULL, old_len, PROT_READ | PROT_WRITE,
		       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (p == MAP_FAILED) {
		perror("mremap_probe: mmap");
		return 1;
	}
	touch_pages(p, old_len);
	void *q = (void *)syscall(SYS_mremap, p, old_len, new_len,
				  MREMAP_MAYMOVE);
	if (q == MAP_FAILED) {
		perror("mremap_probe: mremap");
		return 1;
	}
	touch_pages(q, new_len);
	if (munmap(q, new_len) != 0) {
		perror("mremap_probe: munmap");
		return 1;
	}
	return 0;
}
