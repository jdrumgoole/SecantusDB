#include "pg_query.h"
#include "pg_query_internal.h"

#include <mb/pg_wchar.h>
#include <utils/memutils.h>
#include <utils/memdebug.h>

#ifdef HAVE_PTHREAD
#include <pthread.h>
#endif

#include <signal.h>

const char* progname = "pg_query";

__thread sig_atomic_t pg_query_initialized = 0;

#ifdef HAVE_PTHREAD
static pthread_key_t pg_query_thread_exit_key;
static pthread_once_t pg_query_thread_exit_once = PTHREAD_ONCE_INIT;
static void pg_query_thread_exit(void *key);

/*
 * secantus: one key for the process, not one per thread. A key per thread
 * overwrote the static each time and exhausted the process's keys
 * (PTHREAD_KEYS_MAX is 512 on macOS), and pg_query_exit could not clear the
 * value of the key its own thread had set.
 */
static void pg_query_thread_exit_key_create(void)
{
	pthread_key_create(&pg_query_thread_exit_key, pg_query_thread_exit);
}
#endif

void pg_query_init(void)
{
	if (pg_query_initialized != 0) return;
	pg_query_initialized = 1;

	MemoryContextInit();
	SetDatabaseEncoding(PG_UTF8);

#ifdef HAVE_PTHREAD
	pthread_once(&pg_query_thread_exit_once, pg_query_thread_exit_key_create);
	pthread_setspecific(pg_query_thread_exit_key, TopMemoryContext);
#endif
}

void pg_query_free_top_memory_context(MemoryContext context)
{
	Assert(MemoryContextIsValid(context));

	/*
	 * After this, no memory contexts are valid anymore, so ensure that
	 * the current context is the top-level context.
	 */
	Assert(TopMemoryContext == CurrentMemoryContext);

	MemoryContextDeleteChildren(context);

	/* Clean up the aset.c freelist, to leave no unused context behind */
	AllocSetDeleteFreeList(context);

	context->methods->delete_context(context);

	VALGRIND_DESTROY_MEMPOOL(context);

	/* Without this, Valgrind will complain */
	free(context);

	/* Reset pointers */
	TopMemoryContext = NULL;
	CurrentMemoryContext = NULL;
	ErrorContext = NULL;
}

#ifdef HAVE_PTHREAD
static void pg_query_thread_exit(void *key)
{
	MemoryContext context = (MemoryContext) key;
	pg_query_free_top_memory_context(context);
}
#endif

/*
 * secantus: free this thread's memory contexts while its thread-locals are
 * still there. The key destructor above can run after they are gone -- on
 * macOS a thread's `__thread` storage is torn down before a key created
 * later than dyld's -- and then reads the context freelist as empty: the
 * freelisted "pg_query" context, about 10 KB, leaked per thread. A caller
 * that runs at thread end (secantus-pg-query's thread-local guard) calls
 * this first; it clears the key so the destructor does not free again, and
 * does nothing on a thread that holds no contexts.
 */
void pg_query_exit(void)
{
	if (!pg_query_initialized || TopMemoryContext == NULL)
		return;
#ifdef HAVE_PTHREAD
	pthread_setspecific(pg_query_thread_exit_key, NULL);
#endif
	pg_query_free_top_memory_context(TopMemoryContext);
	pg_query_initialized = 0;
}

MemoryContext pg_query_enter_memory_context()
{
	MemoryContext ctx = NULL;

	pg_query_init();

	Assert(CurrentMemoryContext == TopMemoryContext);
	ctx = AllocSetContextCreate(TopMemoryContext,
								"pg_query",
								ALLOCSET_DEFAULT_SIZES);
	MemoryContextSwitchTo(ctx);

	return ctx;
}

void pg_query_exit_memory_context(MemoryContext ctx)
{
	// Return to previous PostgreSQL memory context
	MemoryContextSwitchTo(TopMemoryContext);

	MemoryContextDelete(ctx);
	ctx = NULL;
}

void pg_query_free_error(PgQueryError *error)
{
	free(error->message);
	free(error->funcname);
	free(error->filename);

	if (error->context) {
		free(error->context);
	}

	free(error);
}
