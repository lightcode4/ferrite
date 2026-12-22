/*
 * ferrite_ffi — the C ABI the FSKit extension calls.
 *
 * This header and `src/lib.rs` describe the same fourteen functions; `tests/header.rs`
 * (T-243) fails if they ever disagree, in either direction. Treat the rules below as part
 * of the interface, not as documentation:
 *
 *  - Every function returns int32_t: 0 on success, else a POSIX errno. The values this
 *    library actually produces are 2 ENOENT, 5 EIO, 16 EBUSY, 20 ENOTDIR, 22 EINVAL,
 *    28 ENOSPC, 30 EROFS, 66 ENOTEMPTY, 102 EOPNOTSUPP.
 *  - An out parameter is written only on success.
 *  - `FrtVolume` is opaque. A null handle or null path is EINVAL, never a crash.
 *  - Strings and buffers handed out here belong to the caller and are released with
 *    `frt_free_string` / `frt_free_bytes`, and by nothing else.
 */

#ifndef FERRITE_FFI_H
#define FERRITE_FFI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* A mounted volume plus its journal. */
typedef struct FrtVolume FrtVolume;

/* Open `path`; `writable` opens through the journal in `wal_dir` (required when writable). */
int32_t frt_open(const char *path, int32_t writable, const char *wal_dir, FrtVolume **out);

/* Close a handle and finish a clean unmount. Null is a no-op success. */
int32_t frt_close(FrtVolume *h);

/* Directory as JSON: [{"name":"a.txt","dir":false,"size":5,"record":12}, ...]. */
int32_t frt_list(FrtVolume *h, const char *path, char **out_json);

/* One batch of a directory from `cookie_in`; `*out_cookie` resumes after it (F-241). */
int32_t frt_readdir(FrtVolume *h, const char *path, uint64_t cookie_in, size_t max,
                    char **out_json, uint64_t *out_cookie);

/* One path's metadata as JSON: name, dir, size, alloc_size, record, nlink. */
int32_t frt_stat(FrtVolume *h, const char *path, char **out_json);

/* Space and geometry as JSON: cluster_size, cluster_count, free_clusters, free_bytes,
   size_bytes, read_only. */
int32_t frt_statfs(FrtVolume *h, char **out_json);

/* A whole file. Free the buffer with frt_free_bytes. */
int32_t frt_read(FrtVolume *h, const char *path, uint8_t **out_ptr, size_t *out_len);

/* Create or replace a file with `len` bytes from `data`. */
int32_t frt_write(FrtVolume *h, const char *path, const uint8_t *data, size_t len);

/* Create a directory (parents must exist). */
int32_t frt_mkdir(FrtVolume *h, const char *path);

/* Remove a file, or a directory when `recursive` is non-zero and it is not empty. */
int32_t frt_unlink(FrtVolume *h, const char *path, int32_t recursive);

/* Rename or move, replacing an existing file at the destination. */
int32_t frt_rename(FrtVolume *h, const char *from, const char *to);

/* Set a file's length; growing is sparse. */
int32_t frt_truncate(FrtVolume *h, const char *path, uint64_t size);

void frt_free_string(char *s);
void frt_free_bytes(uint8_t *p, size_t len);

#ifdef __cplusplus
}
#endif

#endif /* FERRITE_FFI_H */
