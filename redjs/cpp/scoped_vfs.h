/* The codec's real VFS. Keep the platform file intact: unix locking and
   shared-memory methods downcast sqlite3_file to the platform type. */
typedef struct {
  sqlite3_vfs vfs;
  sqlite3_vfs *os;
  void *policy;
  int notemp;
  int (*check)(void *, const char *, int, int, intptr_t, char *, int);
} ScopedVfs;

typedef struct {
  sqlite3_file file;
  ScopedVfs *scope;
  const char *main;
  int immutable;
  int write;
} ScopedFile;

#ifdef _MSC_VER
#define RJS_THREAD __declspec(thread)
#else
#define RJS_THREAD _Thread_local
#endif
/* A plain connection can acquire a codec through rekey without reopening. */
static RJS_THREAD int scopedKeyed;
static RJS_THREAD int scopedImmutable;
static RJS_THREAD int scopedCreated;

/* An attached database takes the main database's codec, and keeps it after the main one is rekeyed. */
static int rjsAnyCodec(sqlite3 *db) {
  for (int i = 0; i < db->nDb; i++) {
    Codec *codec = i != 1 && db->aDb[i].pBt ? sqlite3mcGetCodec(db, db->aDb[i].zDbSName) : 0;
    if (codec && sqlite3mcIsEncrypted(codec)) return 1;
  }
  return 0;
}

static sqlite3_file *innerFile(sqlite3_file *f) {
  return (sqlite3_file *)(((ScopedFile *)f) + 1);
}

static int scopedClose(sqlite3_file *f) {
  ScopedFile *s = (ScopedFile *)f;
  sqlite3_file *inner = innerFile(f);
  int rc = inner->pMethods->xClose(inner);
  if (s->main) s->scope->check(s->scope->policy, s->main, s->write, 4, 0, 0, 0);
  f->pMethods = 0;
  return rc;
}
static int scopedDevice(sqlite3_file *f) {
  sqlite3_file *inner = innerFile(f);
  return inner->pMethods->xDeviceCharacteristics(inner) |
    (((ScopedFile *)f)->immutable ? SQLITE_IOCAP_IMMUTABLE : 0);
}
#define FORWARD(method, args, ...) static int scoped##method args { \
  sqlite3_file *inner = innerFile(f); \
  return inner->pMethods->x##method(inner, __VA_ARGS__); \
}
FORWARD(Read, (sqlite3_file *f, void *b, int n, rjs_i64 off), b, n, off)
FORWARD(Write, (sqlite3_file *f, const void *b, int n, rjs_i64 off), b, n, off)
FORWARD(Truncate, (sqlite3_file *f, rjs_i64 size), size)
FORWARD(Sync, (sqlite3_file *f, int flags), flags)
FORWARD(FileSize, (sqlite3_file *f, rjs_i64 *size), size)
FORWARD(Lock, (sqlite3_file *f, int level), level)
FORWARD(Unlock, (sqlite3_file *f, int level), level)
FORWARD(CheckReservedLock, (sqlite3_file *f, int *out), out)
FORWARD(FileControl, (sqlite3_file *f, int op, void *arg), op, arg)
FORWARD(ShmMap, (sqlite3_file *f, int i, int size, int map, void volatile **out), i, size, map, out)
FORWARD(ShmLock, (sqlite3_file *f, int off, int n, int flags), off, n, flags)
FORWARD(ShmUnmap, (sqlite3_file *f, int del), del)
FORWARD(Fetch, (sqlite3_file *f, rjs_i64 off, int n, void **out), off, n, out)
FORWARD(Unfetch, (sqlite3_file *f, rjs_i64 off, void *p), off, p)
#undef FORWARD
static int scopedSector(sqlite3_file *f) {
  sqlite3_file *inner = innerFile(f);
  return inner->pMethods->xSectorSize(inner);
}
static void scopedBarrier(sqlite3_file *f) {
  sqlite3_file *inner = innerFile(f);
  inner->pMethods->xShmBarrier(inner);
}
static const sqlite3_io_methods scopedMethods = {
  3, scopedClose, scopedRead, scopedWrite, scopedTruncate, scopedSync, scopedFileSize,
  scopedLock, scopedUnlock, scopedCheckReservedLock, scopedFileControl, scopedSector,
  scopedDevice, scopedShmMap, scopedShmLock, scopedBarrier, scopedShmUnmap, scopedFetch, scopedUnfetch
};

static int scopedOpen(sqlite3_vfs *v, const char *name, sqlite3_file *f, int flags, int *out) {
  ScopedVfs *s = (ScopedVfs *)v;
  ScopedFile *file = (ScopedFile *)f;
  sqlite3_file *inner = innerFile(f);
  int main = (flags & SQLITE_OPEN_MAIN_DB) != 0;
  int actual = flags;
  int rc;
  f->pMethods = 0;
  file->immutable = main && scopedImmutable;
  if (!name) {
    if (s->notemp || scopedKeyed) return SQLITE_CANTOPEN;
  } else {
    rc = s->check(s->policy, name, (flags & SQLITE_OPEN_READWRITE) != 0, main ? 1 : 2, 0, 0, 0);
    if (rc == SQLITE_READONLY && (main || (flags & SQLITE_OPEN_WAL))) {
      flags = (flags & ~(SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE)) | SQLITE_OPEN_READONLY;
    } else if (rc != SQLITE_OK) return rc;
  }
  if (main && (flags & SQLITE_OPEN_CREATE)) {
    int exists = 0;
    rc = s->os->xAccess(s->os, name, SQLITE_ACCESS_EXISTS, &exists);
    if (rc) return rc;
    scopedCreated = !exists;
  }
  rc = s->os->xOpen(s->os, name, inner, flags, &actual);
  if (rc != SQLITE_OK) return rc;
  file->write = (actual & SQLITE_OPEN_READWRITE) != 0;
  if (name) {
#ifdef _WIN32
    intptr_t h = (intptr_t)((winFile *)inner)->h;
#else
    intptr_t h = ((unixFile *)inner)->h;
#endif
    rc = s->check(s->policy, name, file->write, main ? 3 : 5, h, 0, 0);
    if (rc != SQLITE_OK) {
      inner->pMethods->xClose(inner);
      return rc;
    }
  }
  if (out) *out = actual;
  file->scope = s;
  file->main = main ? name : 0;
  f->pMethods = &scopedMethods;
  return SQLITE_OK;
}
static int scopedFull(sqlite3_vfs *v, const char *name, int n, char *out) {
  ScopedVfs *s = (ScopedVfs *)v;
  return s->check(s->policy, name, 0, 0, 0, out, n);
}
static int scopedAccess(sqlite3_vfs *v, const char *name, int flags, int *out) {
  ScopedVfs *s = (ScopedVfs *)v;
  int rc = s->check(s->policy, name, 0, 6, 0, 0, 0);
  return rc ? rc : s->os->xAccess(s->os, name, flags, out);
}
static int scopedDelete(sqlite3_vfs *v, const char *name, int syncDir) {
  ScopedVfs *s = (ScopedVfs *)v;
  int rc = s->check(s->policy, name, 1, 6, 0, 0, 0);
  return rc ? rc : s->os->xDelete(s->os, name, syncDir);
}

int rjs_sql_register(const char *name, void *policy, int notemp,
                     int (*check)(void *, const char *, int, int, intptr_t, char *, int)) {
#ifdef _WIN32
  sqlite3_vfs *os = sqlite3_vfs_find("win32-longpath");
#else
  sqlite3_vfs *os = sqlite3_vfs_find("unix");
#endif
  if (!os) return SQLITE_CANTOPEN;
  ScopedVfs *s = sqlite3_malloc(sizeof *s);
  if (!s) return SQLITE_NOMEM;
  /* The codec's non-file forwarding routines use pAppData for the inner VFS. */
  sqlite3_vfs vfs = {2, sizeof(ScopedFile) + os->szOsFile, os->mxPathname, 0, name, os,
    scopedOpen, scopedDelete, scopedAccess, scopedFull, 0, 0, 0, 0,
    mcVfsRandomness, mcVfsSleep, mcVfsCurrentTime, mcVfsGetLastError, mcVfsCurrentTimeInt64};
  s->vfs = vfs;
  s->os = os;
  s->notemp = notemp;
  s->policy = policy;
  s->check = check;
  int rc = sqlite3_vfs_register(&s->vfs, 0);
  if (!rc) rc = sqlite3mc_vfs_create(name, 0);
  if (rc) {
    sqlite3_vfs_unregister(&s->vfs);
    sqlite3_free(s);
  }
  return rc;
}

void rjs_sql_unregister(const char *name, const char *codec) {
  sqlite3mc_vfs_destroy(codec);
  sqlite3_vfs *v = sqlite3_vfs_find(name);
  sqlite3_vfs_unregister(v);
  sqlite3_free(v);
}

int rjs_sql_open_v2(const char *name, sqlite3 **out, int flags, const char *vfs, int immutable, int *created) {
  int previous = scopedImmutable;
  scopedImmutable = immutable;
  scopedCreated = 0;
  int rc = sqlite3_open_v2(name, out, flags | SQLITE_OPEN_NOMUTEX | SQLITE_OPEN_EXRESCODE, vfs);
  *created = scopedCreated;
  scopedImmutable = previous;
  /* A file's own triggers and views cannot call app functions or write its schema directly. */
  if (*out) {
    sqlite3_db_config(*out, SQLITE_DBCONFIG_DEFENSIVE, 1, (int *)0);
    sqlite3_db_config(*out, SQLITE_DBCONFIG_TRUSTED_SCHEMA, 0, (int *)0);
  }
  return rc;
}
