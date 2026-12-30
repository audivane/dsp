/* Only the in-place Opus entry points are used. Disable the library's
   allocating constructors. Frame scratch stays on the calling thread's
   stack via VAR_ARRAYS or USE_ALLOCA. */
#define OVERRIDE_OPUS_ALLOC
#define OVERRIDE_OPUS_ALLOC_SCRATCH
#define OVERRIDE_OPUS_FREE
#define opus_alloc(size) ((void *)0)
#define opus_alloc_scratch(size) ((void *)0)
#define opus_free(ptr) ((void)0)
