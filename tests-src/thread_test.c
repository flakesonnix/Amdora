/* thread_test.c -- guest pthread_create/join via host threads.
 * Checks: return values through join, mutex-protected counter,
 * pthread_self identity, thread arguments. */
#include <stdio.h>
#include <pthread.h>

static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static long counter = 0;
static pthread_t main_thread;
static int self_ok = 1;

typedef struct { long base; long n; } work_t;

static void *worker(void *arg)
{
    work_t *w = (work_t *)arg;
    long sum = 0;
    for (long i = 0; i < w->n; i++) sum += w->base + i;
    if (pthread_equal(pthread_self(), main_thread)) self_ok = 0;
    return (void *)sum;
}

static void *counter_worker(void *arg)
{
    (void)arg;
    for (int i = 0; i < 5000; i++) {
        pthread_mutex_lock(&mutex);
        counter++;
        pthread_mutex_unlock(&mutex);
    }
    return NULL;
}

int main(void)
{
    int fails = 0;
    main_thread = pthread_self();

    work_t w1 = {100, 4};   /* 100+101+102+103 = 406 */
    work_t w2 = {1000, 3};  /* 1000+1001+1002 = 3003 */
    pthread_t t1, t2;
    if (pthread_create(&t1, NULL, worker, &w1) != 0) { printf("create1 FAIL\n"); fails++; }
    if (pthread_create(&t2, NULL, worker, &w2) != 0) { printf("create2 FAIL\n"); fails++; }
    void *r1 = NULL, *r2 = NULL;
    int rc1 = pthread_join(t1, &r1);
    int rc2 = pthread_join(t2, &r2);
    printf("join sums: %ld %ld rc=%d,%d\n", (long)r1, (long)r2, rc1, rc2);
    if ((long)r1 != 406 || (long)r2 != 3003 || rc1 != 0 || rc2 != 0) fails++;
    if (!self_ok) { printf("pthread_self FAIL\n"); fails++; }

    pthread_t ct[4];
    for (int i = 0; i < 4; i++)
        if (pthread_create(&ct[i], NULL, counter_worker, NULL) != 0) fails++;
    for (int i = 0; i < 4; i++) pthread_join(ct[i], NULL);
    printf("counter=%ld\n", counter);
    if (counter != 20000) fails++;

    printf("thread_test: %s\n", fails ? "FAIL" : "PASS");
    return fails ? 1 : 0;
}
