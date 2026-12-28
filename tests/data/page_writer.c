/* Writes pages of its memory at random, for ever, in an order that can be computed again.
 *
 *   page_writer MIB PAGES_PER_MS
 *
 * Step n picks a page from n alone and fills it with words made of n and the page's number, or
 * with zeros when n is a multiple of 8. So the number of steps done says what every page holds,
 * and memory put together from two moments does not fit any number of steps. Before a page is
 * written it is checked for what its last write left there. SIGUSR1 checks all of them, from a
 * replay of every step, and prints "verified N steps". A page that is wrong ends the program with
 * "WRONG".
 */
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <time.h>

#define WORDS 512

static volatile sig_atomic_t asked;
static void ask(int signal) { (void)signal; asked = 1; }

static uint64_t mix(uint64_t x)
{
    x += 0x9e3779b97f4a7c15u;
    x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9u;
    x = (x ^ (x >> 27)) * 0x94d049bb133111ebu;
    return x ^ (x >> 31);
}

static uint64_t word(uint64_t step, uint64_t page, uint64_t i)
{
    return step && step % 8 == 0 ? 0 : (step << 32) + page * WORDS + i + 1;
}

static void check(const uint64_t *memory, uint64_t page, uint64_t step, uint64_t now)
{
    for (uint64_t i = 0; i < WORDS; i++) {
        uint64_t is = memory[page * WORDS + i];
        if (is != word(step, page, i)) {
            printf("WRONG at step %lu: page %lu word %lu is %#lx, and step %lu wrote %#lx\n",
                   now, page, i, is, step, word(step, page, i));
            fflush(stdout);
            exit(1);
        }
    }
}

int main(int argc, char **argv)
{
    if (argc != 3)
        return 2;
    uint64_t pages = strtoull(argv[1], 0, 10) * 256, per_ms = strtoull(argv[2], 0, 10);
    uint64_t *memory = mmap(0, pages * 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    uint64_t *last = calloc(pages, 8), *replay = malloc(pages * 8);
    if (memory == MAP_FAILED || !last || !replay)
        return 3;
    signal(SIGUSR1, ask);
    for (uint64_t page = 0; page < pages; page++)
        for (uint64_t i = 0; i < WORDS; i++)
            memory[page * WORDS + i] = word(0, page, i);
    printf("filled\n");
    fflush(stdout);
    for (uint64_t step = 1;; step++) {
        uint64_t page = mix(step) % pages;
        check(memory, page, last[page], step);
        for (uint64_t i = 0; i < WORDS; i++)
            ((volatile uint64_t *)memory)[page * WORDS + i] = word(step, page, i);
        last[page] = step;
        if (asked) {
            asked = 0;
            for (uint64_t p = 0; p < pages; p++)
                replay[p] = 0;
            for (uint64_t s = 1; s <= step; s++)
                replay[mix(s) % pages] = s;
            for (uint64_t p = 0; p < pages; p++)
                check(memory, p, replay[p], step);
            printf("verified %lu steps\n", step);
            fflush(stdout);
        }
        if (step % per_ms == 0)
            nanosleep(&(struct timespec){0, 1000000}, 0);
    }
}
