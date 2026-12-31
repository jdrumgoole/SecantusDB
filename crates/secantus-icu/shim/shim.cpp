// The C ABI src/lib.rs calls. Nothing here throws: ICU reports through UErrorCode.
#include <string.h>

#include <new>

#include "unicode/coll.h"
#include "unicode/locid.h"
#include "unicode/stringpiece.h"
#include "unicode/tblcoll.h"
#include "unicode/ucol.h"
#include "unicode/udata.h"
#include "unicode/unistr.h"

#ifndef U_LIB_SUFFIX_C_NAME
#error "build.rs must define U_LIB_SUFFIX_C_NAME, or these symbols clash with a system ICU"
#endif

using icu::Collator;
using icu::Locale;
using icu::StringPiece;
using icu::UnicodeString;

namespace {

// Copies s with its NUL. False when it does not fit.
bool copy_name(const char *s, char *out, size_t cap) {
    const size_t n = strlen(s) + 1;
    if (n > cap) return false;
    memcpy(out, s, n);
    return true;
}

}  // namespace

extern "C" {

// Locale names live in fixed buffers of this size on the Rust side.
enum { SECANTUS_ICU_BOGUS = 1 };

int32_t secantus_icu_set_data(const void *data) {
    UErrorCode status = U_ZERO_ERROR;
    udata_setCommonData(data, &status);
    // No fallback to files: a missing item is an error, not a search of the disk.
    if (U_SUCCESS(status)) udata_setFileAccess(UDATA_NO_FILES, &status);
    return status;
}

// Opens the collator of a locale. *flags has SECANTUS_ICU_BOGUS, and *out stays null, when
// icu::Locale calls the locale bogus. Returns a UErrorCode, positive on failure.
int32_t secantus_icu_open(const char *locale, Collator **out, int32_t *flags, char *name,
                          char *valid, size_t cap) {
    *out = nullptr;
    *flags = 0;
    const Locale loc(locale);
    if (loc.isBogus()) {
        *flags = SECANTUS_ICU_BOGUS;
        return U_ZERO_ERROR;
    }
    UErrorCode status = U_ZERO_ERROR;
    Collator *coll = Collator::createInstance(loc, status);
    if (U_SUCCESS(status) && coll == nullptr) status = U_MEMORY_ALLOCATION_ERROR;
    if (U_SUCCESS(status)) {
        const Locale got = coll->getLocale(ULOC_VALID_LOCALE, status);
        if (U_SUCCESS(status) &&
            !(copy_name(loc.getName(), name, cap) && copy_name(got.getName(), valid, cap))) {
            status = U_BUFFER_OVERFLOW_ERROR;
        }
    }
    if (U_FAILURE(status)) {
        delete coll;
        return status;
    }
    *out = coll;
    return U_ZERO_ERROR;
}

void secantus_icu_close(Collator *coll) { delete coll; }

int32_t secantus_icu_get_attribute(const Collator *coll, int32_t attr, int32_t *value) {
    UErrorCode status = U_ZERO_ERROR;
    *value = coll->getAttribute(static_cast<UColAttribute>(attr), status);
    return status;
}

int32_t secantus_icu_set_attribute(Collator *coll, int32_t attr, int32_t value) {
    UErrorCode status = U_ZERO_ERROR;
    coll->setAttribute(static_cast<UColAttribute>(attr), static_cast<UColAttributeValue>(value),
                       status);
    return status;
}

int32_t secantus_icu_max_variable(const Collator *coll) { return coll->getMaxVariable(); }

int32_t secantus_icu_set_max_variable(Collator *coll, int32_t group) {
    UErrorCode status = U_ZERO_ERROR;
    coll->setMaxVariable(static_cast<UColReorderCode>(group), status);
    return status;
}

// Returns a UErrorCode; *order is -1, 0 or 1.
int32_t secantus_icu_compare(const Collator *coll, const char *a, int32_t alen, const char *b,
                             int32_t blen, int32_t *order) {
    UErrorCode status = U_ZERO_ERROR;
    *order = coll->compareUTF8(StringPiece(a, alen), StringPiece(b, blen), status);
    return status;
}

// Writes at most cap bytes of the key and returns the length it needs, final NUL included;
// 0 when memory ran out.
int32_t secantus_icu_sort_key(const Collator *coll, const char *s, int32_t len, uint8_t *out,
                              int32_t cap) {
    const UnicodeString u = UnicodeString::fromUTF8(StringPiece(s, len));
    if (u.isBogus()) return 0;
    return coll->getSortKey(u, out, cap);
}

}  // extern "C"
