/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

/*
 * rdtsc_record: reads the virtual TSC twice, then RDTSCP with RCX preset to
 * all ones. It prints whether time advanced and the AUX value Detcore chose,
 * so a backend that preserves the guest's RCX cannot pass by accident.
 */

#include <stdint.h>
#include <stdio.h>

static uint64_t read_rdtsc(void) {
  uint32_t low;
  uint32_t high;
  __asm__ volatile("rdtsc" : "=a"(low), "=d"(high));
  return ((uint64_t)high << 32) | low;
}

int main(void) {
  uint64_t first = read_rdtsc();
  uint64_t second = read_rdtsc();
  uint32_t low;
  uint32_t high;
  uint32_t aux;
  __asm__ volatile(
      "mov $4294967295, %%ecx\n\t"
      "rdtscp"
      : "=a"(low), "=d"(high), "=c"(aux));
  uint64_t third = ((uint64_t)high << 32) | low;
  printf(
      "advancing=%d aux=%u\n",
      first < second && second < third ? 1 : 0,
      aux);
  return first < second && second < third && aux == 0 ? 0 : 1;
}
