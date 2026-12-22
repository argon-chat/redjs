// redjs C++ glue: the parts of JSC that are only reachable through the
// *internal* C++ API (fast JSFunction host bindings, CallFrame/JSValue ABI
// export, direct typed-array/promise/heap access, Options).
//
// Everything here is `extern "C"` with the `rjs_` prefix; the Rust crate
// re-exports it (plus pure C-API calls) as the stable `redjs_` ABI.
//
// Compiled with clang-cl /std:c++23preview against the Bun WebKit prebuilt's
// internal headers; cmakeconfig.h is force-included by build.rs so this TU
// matches the prebuilt's ABI exactly (see build.rs).
//
// Threading: every entry takes the VM's API lock (recursive, cheap when
// already held). Host callbacks run with the lock already held by JSC, so
// nested rjs_* calls from inside a callback are fine.
//
// Value lifetime contract (important for the C# side): an EncodedJSValue held
// in native stack/registers is protected by JSC's conservative stack scan
// while this thread is inside the VM. Storing a value into heap memory (C#
// object fields, Rust collections) requires rjs_protect / a strong handle.

#include <JavaScriptCore/JavaScript.h>
#include <JavaScriptCore/APICast.h>
#include <JavaScriptCore/CallData.h>
#include <JavaScriptCore/DeferredWorkTimer.h>
#include <JavaScriptCore/Completion.h>
#include <JavaScriptCore/CachedBytecode.h>
#include <JavaScriptCore/CachedTypes.h>
#include <JavaScriptCore/CodeCache.h>
#include <JavaScriptCore/JSCBytecodeCacheVersion.h>
#include <JavaScriptCore/ParserError.h>
#include <JavaScriptCore/SourceCodeKey.h>
#include <JavaScriptCore/Strong.h>
#include <JavaScriptCore/UnlinkedProgramCodeBlock.h>
#include <JavaScriptCore/UnlinkedModuleProgramCodeBlock.h>
#include <JavaScriptCore/Error.h>
#include <JavaScriptCore/ExceptionHelpers.h>
#include <JavaScriptCore/ExceptionScope.h>
#include <JavaScriptCore/JSCast.h>
#include <JavaScriptCore/AOTObject.h>
#include <JavaScriptCore/Heap.h>
#include <JavaScriptCore/HeapProfiler.h>
#include <JavaScriptCore/HeapSnapshot.h>
#include <JavaScriptCore/HeapSnapshotBuilder.h>
#include <JavaScriptCore/HeapIterationScope.h>
#include <JavaScriptCore/Identifier.h>
#include <JavaScriptCore/InitializeThreading.h>
#include <JavaScriptCore/JSArray.h>
#include <JavaScriptCore/JSCellButterfly.h>
#include <JavaScriptCore/JSMapInlines.h>
#include <JavaScriptCore/JSSetInlines.h>
#include <JavaScriptCore/MarkedSpaceInlines.h>
#include <JavaScriptCore/JSArrayBuffer.h>
#include <JavaScriptCore/JSArrayBufferView.h>
#include <JavaScriptCore/JSCInlines.h>
#include <JavaScriptCore/JSCJSValue.h>
#include <JavaScriptCore/JSFunction.h>
#include <JavaScriptCore/JSFunctionInlines.h>
#include <JavaScriptCore/FunctionExecutable.h>
#include <JavaScriptCore/NativeExecutable.h>
#include <JavaScriptCore/JSGlobalObject.h>
#include <JavaScriptCore/JSLock.h>
#include <JavaScriptCore/JSModuleLoader.h>
#include <JavaScriptCore/ModuleRegistryEntry.h>
#include <JavaScriptCore/JSSourceCode.h>
#include <JavaScriptCore/GlobalObjectMethodTable.h>
#include <JavaScriptCore/JSPromise.h>
#include <JavaScriptCore/AsyncIteratorPrototype.h>
#include <JavaScriptCore/MicrotaskQueue.h>
#include <JavaScriptCore/JSString.h>
#include <JavaScriptCore/ObjectConstructor.h>
#include <JavaScriptCore/Options.h>
#include <JavaScriptCore/SourceCode.h>
#include <JavaScriptCore/SourceOrigin.h>
#include <JavaScriptCore/ThrowScope.h>
#include <JavaScriptCore/TypedArrayType.h>
#include <JavaScriptCore/VM.h>
#include <wtf/NakedPtr.h>
#include <wtf/SIMDUTF.h>
#include <wtf/text/WTFString.h>
#include <wtf/text/StringBuilder.h>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <unicode/udata.h>
#if REDJS_DEBUGGER
#include "debugger.h"
#endif

// JSC registers unwind info for its JIT pool, LLInt and vmEntry with
// `RtlAddGrowableFunctionTable` (oven-sh/WebKit #315/#442), which lives in
// ntdll.lib. build.rs puts ntdll on the list for every cargo link; this
// directive puts it in the objects, so a consumer that links the THIN
// redjs.lib by hand (a C# host's NativeAOT csproj) gets it without having to
// learn that it changed.
#if defined(_WIN32)
#pragma comment(lib, "ntdll")
#endif

using namespace JSC;

namespace {

constexpr int32_t RJS_OK = 0;
constexpr int32_t RJS_EXCEPTION = 1;
constexpr int32_t RJS_BAD_ARG = 2;

inline JSGlobalObject* G(void* g) { return static_cast<JSGlobalObject*>(g); }

// JSLockHolder, skipped when this thread already holds the VM's lock — every call made from a host
// function. A nested JSLockHolder only bumps the lock count, behind a VM ref and unref.
class RjsLock final {
public:
    explicit RjsLock(VM& vm)
    {
        if (!vm.apiLock().currentThreadIsHoldingLock())
            m_holder.emplace(vm);
    }

private:
    std::optional<JSLockHolder> m_holder;
};

// Bun's WebKit fork removed CatchScope.h; VM::exception()/clearException()
// are private. ExceptionScope (protected ctor, public exception() +
// tryClearException()) gives us the sanctioned access path — this is the
// release-mode CatchScope in all but name.
class RjsCatchScope final : public ExceptionScope {
public:
    ALWAYS_INLINE RjsCatchScope(VM& vm)
        : ExceptionScope(vm)
    {
    }
};

// Returns true and stores the exception value into *out if the VM holds a
// pending exception (clearing it unless it's a termination request). `out`
// may be null (exception swallowed).
inline bool takeException(VM& vm, uint64_t* out)
{
    RjsCatchScope scope(vm);
    if (Exception* e = scope.exception()) {
        if (out)
            *out = JSValue::encode(e->value());
        (void)scope.tryClearException();
        return true;
    }
    return false;
}

// JSC itself never refuses entry to a VM whose execution is forbidden, so
// every native call into script checks the flag. A terminated agent answers
// each one with its termination exception.
inline bool forbidsExecution(VM& vm, uint64_t* out)
{
    if (!vm.executionForbidden()) [[likely]]
        return false;
    if (out)
        *out = JSValue::encode(vm.ensureTerminationException()->value());
    return true;
}

// Our stable typed-array kind ids (mirrored in ffi.rs / C#).
enum RjsTaKind : uint32_t {
    RJS_TA_NONE = 0,
    RJS_TA_I8 = 1,
    RJS_TA_U8 = 2,
    RJS_TA_U8C = 3,
    RJS_TA_I16 = 4,
    RJS_TA_U16 = 5,
    RJS_TA_I32 = 6,
    RJS_TA_U32 = 7,
    RJS_TA_F32 = 8,
    RJS_TA_F64 = 9,
    RJS_TA_BIGI64 = 10,
    RJS_TA_BIGU64 = 11,
    RJS_TA_DATAVIEW = 12,
    RJS_TA_F16 = 13,
};

uint32_t mapTypedArrayType(TypedArrayType t)
{
    switch (t) {
    case TypeInt8: return RJS_TA_I8;
    case TypeUint8: return RJS_TA_U8;
    case TypeUint8Clamped: return RJS_TA_U8C;
    case TypeInt16: return RJS_TA_I16;
    case TypeUint16: return RJS_TA_U16;
    case TypeInt32: return RJS_TA_I32;
    case TypeUint32: return RJS_TA_U32;
    case TypeFloat32: return RJS_TA_F32;
    case TypeFloat64: return RJS_TA_F64;
    case TypeBigInt64: return RJS_TA_BIGI64;
    case TypeBigUint64: return RJS_TA_BIGU64;
    case TypeDataView: return RJS_TA_DATAVIEW;
    case TypeFloat16: return RJS_TA_F16;
    default: return RJS_TA_NONE;
    }
}

// Our stable property-attribute bits -> JSC's.
unsigned mapAttributes(uint32_t a)
{
    unsigned r = 0;
    if (a & 1) r |= PropertyAttribute::ReadOnly;
    if (a & 2) r |= PropertyAttribute::DontEnum;
    if (a & 4) r |= PropertyAttribute::DontDelete;
    return r;
}

} // namespace

// ---------------------------------------------------------------------------
// ABI layout export: everything the C# side needs to decode JSValues and read
// host-call CallFrames with zero FFI calls. Filled from the real headers this
// TU is compiled against, so it can never drift from the prebuilt.
// ---------------------------------------------------------------------------

struct RjsLayout {
    uint32_t abiVersion;
    // Byte offsets from the CallFrame pointer passed to host functions.
    uint32_t cfArgcOffset;   // u32 argumentCountIncludingThis (payload half)
    uint32_t cfThisOffset;   // EncodedJSValue `this`
    uint32_t cfArgsOffset;   // EncodedJSValue args[0] (contiguous upward)
    uint32_t cfCalleeOffset; // JSObject* callee
    uint32_t reserved0;
    // JSVALUE64 NaN-boxing constants.
    uint64_t tagNumber;          // JSValue::NumberTag
    uint64_t doubleEncodeOffset; // JSValue::DoubleEncodeOffset
    uint64_t notCellMask;        // JSValue::NotCellMask
    uint64_t valueUndefined;
    uint64_t valueNull;
    uint64_t valueTrue;
    uint64_t valueFalse;
};

extern "C" void rjs_layout(RjsLayout* out)
{
    out->abiVersion = 1;
    out->cfArgcOffset = static_cast<uint32_t>(CallFrameSlot::argumentCountIncludingThis) * sizeof(Register);
    out->cfThisOffset = static_cast<uint32_t>(CallFrameSlot::thisArgument) * sizeof(Register);
    out->cfArgsOffset = static_cast<uint32_t>(CallFrameSlot::firstArgument) * sizeof(Register);
    out->cfCalleeOffset = static_cast<uint32_t>(CallFrameSlot::callee) * sizeof(Register);
    out->reserved0 = 0;
    out->tagNumber = static_cast<uint64_t>(JSValue::NumberTag);
    out->doubleEncodeOffset = static_cast<uint64_t>(JSValue::DoubleEncodeOffset);
    out->notCellMask = static_cast<uint64_t>(JSValue::NotCellMask);
    out->valueUndefined = JSValue::encode(jsUndefined());
    out->valueNull = JSValue::encode(jsNull());
    out->valueTrue = JSValue::encode(jsBoolean(true));
    out->valueFalse = JSValue::encode(jsBoolean(false));
}

// ---------------------------------------------------------------------------
// Init / lifecycle
// ---------------------------------------------------------------------------

// The bun-webkit static ICU expects the common data to be handed over
// explicitly (u_init otherwise fails with U_FILE_ACCESS_ERROR and every
// Intl/toLocale* API breaks). Same wiring Bun does at startup.
//
// Version-agnostic on purpose: ICU renames every export by its major version
// (`udata_setCommonData` is `udata_setCommonData_78` at link time) and names
// the data blob the same way (`icudt78_dat`). Both names come from the
// prebuilt's own headers — <unicode/udata.h> carries the renaming and
// U_ICUDATA_ENTRY_POINT expands to the blob's symbol — so an ICU bump in the
// prebuilt is a recompile, not an edit.
#if !defined(__APPLE__)
extern "C" const char U_ICUDATA_ENTRY_POINT[];

// A package handed over by the embedder (`icu::set_common_data`). ICU searches its common data in
// the order it was set, so this one is found before the linked one.
static const void* rjsIcuCommonData;

extern "C" void rjs_icu_set_common_data(const void* data)
{
    rjsIcuCommonData = data;
}

extern "C" const void* rjs_icu_linked_data()
{
    return U_ICUDATA_ENTRY_POINT;
}
#endif

extern "C" int32_t rjs_init(const char* options)
{
#if !defined(__APPLE__)
    static std::once_flag icuReady;
    std::call_once(icuReady, [] {
        UErrorCode err = U_ZERO_ERROR;
        if (rjsIcuCommonData) {
            udata_setCommonData(rjsIcuCommonData, &err);
            if (U_FAILURE(err))
                fprintf(stderr, "[redjs] udata_setCommonData (embedder data) failed: %s (%d)\n", u_errorName(err), static_cast<int>(err));
            err = U_ZERO_ERROR;
        }
        udata_setCommonData(U_ICUDATA_ENTRY_POINT, &err);
        if (U_FAILURE(err))
            fprintf(stderr, "[redjs] udata_setCommonData failed: %s (%d)\n", u_errorName(err), static_cast<int>(err));
    });
#endif
    // JSC selects its interpreter call paths during initialization, before the first VM.
    bool configured = false;
    bool valid = true;
    JSC::initialize([&] {
        configured = true;
        Options::useAwaitDictionary() = true;
        if (options && *options)
            valid = Options::setOptions(options);
#if REDJS_NO_WASM
        Options::useWasm() = false;
#endif
#if REDJS_DEBUGGER
        rjsDebuggerInstallTrap();
#endif
    });
    if (!configured && options && *options)
        valid = Options::setOptions(options);
    return valid ? RJS_OK : RJS_BAD_ARG;
}

extern "C" int32_t rjs_set_options(const char* options)
{
    if (!options)
        return RJS_BAD_ARG;
    return Options::setOptions(options) ? RJS_OK : RJS_BAD_ARG;
}

extern "C" uint64_t rjs_global(void* g)
{
    return JSValue::encode(JSValue(G(g)));
}

extern "C" uint64_t rjs_global_this(void* g)
{
    RjsLock lock(G(g)->vm());
    return JSValue::encode(G(g)->globalThis());
}

// The global object's prototype is immutable to script and to JSObjectSetPrototype.
extern "C" int32_t rjs_global_reset_prototype(void* g, uint64_t prototype)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    JSValue value = JSValue::decode(prototype);
    if (!value.isObject())
        return RJS_BAD_ARG;
    G(g)->resetPrototype(vm, value);
    return RJS_OK;
}

extern "C" void rjs_lock(void* g)
{
    G(g)->vm().apiLock().lock();
}

extern "C" void rjs_unlock(void* g)
{
    G(g)->vm().apiLock().unlock();
}

extern "C" int32_t rjs_realm_drain(void* g);

namespace {
inline bool isRealm(JSGlobalObject*);
void routeHostDeferred(VM&);
void queueRealmOrVM(VM&, JSGlobalObject*, QueuedTask&&);
}

extern "C" void rjs_drain_microtasks(void* g)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
#if REDJS_DEBUGGER
    if (rjsDebuggerIsPaused(vm))
        return;
    rjsDebuggerAtRest(vm);
#endif
    if (isRealm(G(g))) {
        rjs_realm_drain(g);
        return;
    }
    // Async engine work (WebAssembly.instantiate compilation, Atomics.waitAsync
    // …) resolves its promises through the VM's DeferredWorkTimer, which is
    // normally serviced by a host run loop we don't run — pump it here so
    // those promises settle on the frame tick, then drain the microtasks it
    // queued.
    vm.deferredWorkTimer->doWork(vm);
    routeHostDeferred(vm);
    vm.drainMicrotasks();
}

// 1 if JS is on this VM's stack right now (any VMEntryScope is live) — the
// "JS execution context stack is empty" test HTML's microtask checkpoint
// hinges on. `web::checkpoint` runs its hooks only when this is 0.
extern "C" int32_t rjs_in_js(void* g)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
#if REDJS_DEBUGGER
    if (rjsDebuggerIsPaused(vm))
        return 1;
#endif
    return vm.isEntered() ? 1 : 0;
}

// 1 when the last collection of `g`'s heap found the cell `v` live. For tests that check what a
// collection keeps; meaningful only until the next one starts.
extern "C" int32_t rjs_marked_by_last_collection(void* g, uint64_t v)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    JSValue value = JSValue::decode(v);
    if (!value.isCell())
        return 0;
    return vm.heap.isMarked(value.asCell()) ? 1 : 0;
}

extern "C" void rjs_gc(void* g, int32_t mode)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    switch (mode) {
    case 1: vm.heap.collectNow(Sync, CollectionScope::Eden); break;
    case 2: vm.heap.collectAsync(CollectionScope::Full); break;
    default: vm.heap.collectNow(Sync, CollectionScope::Full); break;
    }
}

struct RjsHeapStats {
    uint64_t heapSize;
    uint64_t heapCapacity;
    uint64_t extraMemory;
    uint64_t objectCount;
    uint64_t protectedObjectCount;
    uint64_t globalObjectCount;
};

extern "C" void rjs_heap_stats(void* g, RjsHeapStats* out)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    out->heapSize = vm.heap.size();
    out->heapCapacity = vm.heap.capacity();
    out->extraMemory = vm.heap.extraMemorySize();
    out->objectCount = vm.heap.objectCount();
    out->protectedObjectCount = vm.heap.protectedObjectCount();
    out->globalObjectCount = vm.heap.globalObjectCount();
}

struct RjsHeapMark {
    uint32_t node;
    uint32_t labelLength;
    double value;
};

struct RjsHeapSnapshot {
    void* owner;
    const void* json;
    size_t jsonLength;
    const RjsHeapMark* marks;
    size_t markCount;
    const uint8_t* labels;
    size_t labelsLength;
    int32_t is8Bit;
};

namespace {

struct SnapshotOwner {
    WTF_DEPRECATED_MAKE_FAST_ALLOCATED(SnapshotOwner);
public:
    String json;
    Vector<RjsHeapMark> marks;
    Vector<uint8_t> labels;
};

// Finds the plain objects with an own number under `key`. It only looks at data properties, so no JS
// runs and nothing is allocated while the snapshot is being written.
class MarkedObjects final : public HeapSnapshotBuilder::Client {
    WTF_DEPRECATED_MAKE_FAST_ALLOCATED(MarkedObjects);
    WTF_OVERRIDE_DELETE_FOR_CHECKED_PTR(MarkedObjects);
public:
    struct Found {
        JSCell* cell;
        double value;
        String label;
    };

    MarkedObjects(VM& vm, const Identifier& key, const Identifier& label)
        : m_vm(vm)
        , m_key(key)
        , m_label(label)
    {
    }

    bool heapSnapshotBuilderIsElement(const HeapSnapshotBuilder&, JSCell* cell) final
    {
        JSValue value = read(cell, m_key);
        if (!value || !value.isNumber())
            return false;
        JSValue label = read(cell, m_label);
        String text;
        if (label && label.isString() && !asString(label)->isRope())
            text = asString(label)->tryGetValue(false).data;
        found.append({ cell, value.asNumber(), WTF::move(text) });
        return true;
    }

    Vector<Found> found;

private:
    JSValue read(JSCell* cell, const Identifier& name)
    {
        if (cell->type() == FinalObjectType) {
            unsigned attributes = 0;
            PropertyOffset offset = cell->structure()->getConcurrently(name.impl(), attributes);
            if (offset == invalidOffset || attributes & PropertyAttribute::AccessorOrCustomAccessorOrValue)
                return { };
            return asObject(cell)->getDirect(offset);
        }
        if (!cell->inherits<AOT::Object>())
            return { };
        JSObject* object = asObject(cell);
        PropertySlot slot(object, PropertySlot::InternalMethodType::VMInquiry, &m_vm);
        if (!AOT::Object::getOwnPropertySlot(object, object->globalObject(), name, slot) || !slot.isValue())
            return { };
        return slot.getValue(object->globalObject(), name);
    }

    VM& m_vm;
    const Identifier& m_key;
    const Identifier& m_label;
};

constexpr unsigned maxKeyLength = 256;

template<typename Table>
void addEntries(HeapSnapshotBuilder& builder, VM& vm, Table* table)
{
    JSCell* storage = table->storage();
    if (!storage)
        return;
    for (uint32_t entry = 0;; ++entry) {
        auto next = Table::Helper::transitAndNext(vm, *storage, entry);
        if (!next.storage)
            return;
        entry = next.entry;
        if (next.key.isCell())
            builder.analyzeEdge(table, next.key.asCell(), RootMarkReason::None);
        if (!next.value || !next.value.isCell())
            continue;
        JSCell* value = next.value.asCell();
        if (next.key.isString() && !asString(next.key)->isRope() && asString(next.key)->length() <= maxKeyLength) {
            Identifier name = Identifier::fromString(vm, String { asString(next.key)->tryGetValue(false).data });
            builder.analyzePropertyNameEdge(table, value, name.impl());
        } else if (next.key.isUInt32())
            builder.analyzeIndexEdge(table, value, next.key.asUInt32());
        else
            builder.analyzeEdge(table, value, RootMarkReason::None);
    }
}

// JSC marks the contents of a JSCellButterfly, which holds the entries of a Map or Set and bound
// arguments, without reporting who refers to them.
void addHiddenEdges(HeapSnapshotBuilder& builder, VM& vm)
{
    Vector<JSCellButterfly*> lists;
    HashSet<JSCell*> tables;
    HeapIterationScope scope(vm.heap);
    vm.heap.objectSpace().forEachLiveCell(scope, [&](HeapCell* heapCell, HeapCell::Kind kind) -> IterationStatus {
        if (!isJSCellKind(kind))
            return IterationStatus::Continue;
        JSCell* cell = static_cast<JSCell*>(heapCell);
        if (cell->type() == JSCellButterflyType)
            lists.append(uncheckedDowncast<JSCellButterfly>(cell));
        else if (cell->type() == JSMapType) {
            auto* map = uncheckedDowncast<JSMap>(cell);
            tables.add(map->storage());
            addEntries(builder, vm, map);
        } else if (cell->type() == JSSetType) {
            auto* set = uncheckedDowncast<JSSet>(cell);
            tables.add(set->storage());
            addEntries(builder, vm, set);
        }
        return IterationStatus::Continue;
    });
    for (auto* list : lists) {
        if (!hasContiguous(list->indexingType()) || tables.contains(list))
            continue;
        for (unsigned i = 0; i < list->publicLength(); ++i) {
            JSValue value = list->toButterfly()->contiguous().atUnsafe(i).get();
            if (value && value.isCell())
                builder.analyzeIndexEdge(list, value.asCell(), i);
        }
    }
}

} // namespace

// Collects garbage and writes every live cell and reference of `g`'s VM as JSC's heap snapshot JSON.
// Objects with an own number under `key` are listed in `marks`, with their own string under `label`.
// 0: done, free with rjs_heap_snapshot_free on any thread. 1: the heap does not fit in a snapshot.
// The VM keeps the cells of each snapshot, so that a cell has the same number in the next one, until
// rjs_heap_snapshots_clear.
extern "C" int32_t rjs_heap_snapshot(void* g, const uint8_t* key, size_t keyLength, const uint8_t* label, size_t labelLength, RjsHeapSnapshot* out)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    Identifier keyName = Identifier::fromString(vm, String::fromUTF8(std::span { key, keyLength }));
    Identifier labelName = Identifier::fromString(vm, String::fromUTF8(std::span { label, labelLength }));
    MarkedObjects marked(vm, keyName, labelName);
    HeapProfiler& profiler = vm.ensureHeapProfiler();
    auto owner = makeUnique<SnapshotOwner>();
    {
        HeapSnapshotBuilder builder(profiler);
        builder.buildSnapshot();
        DeferGCForAWhile deferGC(vm);
        addHiddenEdges(builder, vm);
        if (keyLength)
            builder.setClient(&marked);
        owner->json = builder.json();
        builder.setClient(nullptr);
        if (owner->json.isNull() || builder.hasOverflowed())
            return 1;
        for (auto& found : marked.found) {
            for (HeapSnapshot* snapshot = profiler.mostRecentSnapshot(); snapshot; snapshot = snapshot->previous()) {
                auto node = snapshot->nodeForCell(found.cell);
                if (!node)
                    continue;
                auto text = makeUTF8CString(found.label);
                owner->marks.append({ node->identifier, static_cast<uint32_t>(text.length()), found.value });
                owner->labels.append(byteCast<uint8_t>(text.span()));
                break;
            }
        }
    }
    out->is8Bit = owner->json.is8Bit() ? 1 : 0;
    out->json = owner->json.is8Bit() ? static_cast<const void*>(owner->json.span8().data()) : static_cast<const void*>(owner->json.span16().data());
    out->jsonLength = owner->json.length();
    out->marks = owner->marks.span().data();
    out->markCount = owner->marks.size();
    out->labels = owner->labels.span().data();
    out->labelsLength = owner->labels.size();
    out->owner = owner.release();
    return 0;
}

extern "C" void rjs_heap_snapshot_free(void* owner)
{
    delete static_cast<SnapshotOwner*>(owner);
}

extern "C" void rjs_heap_snapshots_clear(void* g)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    if (HeapProfiler* profiler = vm.heapProfiler())
        profiler->clearSnapshots();
}

#include <wtf/RAMSize.h>
#include <atomic>
#include <mutex>
#include <unordered_map>

struct RjsGcStats {
    uint64_t edenCollections;
    uint64_t fullCollections;
    double edenMs;
    double fullMs;
    double lastMs;
    uint64_t ramSize;
};

namespace {

// Lease bytes (rjs_arraybuffer_lease) the heap still counts, by VM identifier. The host owns that
// memory, so it is left out of the heap limit and of rjs_heap_usage. The heap counts a buffer from
// its creation until the first collection that finds it gone or empty; an eden collection keeps
// what the last one counted for buffers older than it, so a lease revoked after a collection
// counts until the next full one.
struct VmLeases {
    uint64_t live { 0 };
    uint64_t untilNext { 0 };
    uint64_t untilFull { 0 };
    uint64_t collections { 0 };
};

struct LeaseState {
    uint64_t vm;
    uint64_t length;
    uint64_t bornAt;
    const ArrayBuffer* buffer { nullptr };
    bool revoked { false };
};

std::mutex& leaseLock()
{
    static std::mutex* lock = new std::mutex;
    return *lock;
}

std::unordered_map<uint64_t, VmLeases>& leases()
{
    static auto* leases = new std::unordered_map<uint64_t, VmLeases>;
    return *leases;
}

std::unordered_map<const ArrayBuffer*, std::shared_ptr<LeaseState>>& leaseStates()
{
    static auto* states = new std::unordered_map<const ArrayBuffer*, std::shared_ptr<LeaseState>>;
    return *states;
}

// Under leaseLock.
void forgetIfIdle(std::unordered_map<uint64_t, VmLeases>::iterator found)
{
    auto& e = found->second;
    if (!e.live && !e.untilNext && !e.untilFull)
        leases().erase(found);
}

uint64_t leasedBytes(uint64_t vm)
{
    std::lock_guard guard(leaseLock());
    auto found = leases().find(vm);
    return found == leases().end() ? 0 : found->second.live + found->second.untilNext + found->second.untilFull;
}

size_t withoutLeases(size_t bytes, uint64_t vm)
{
    uint64_t leased = leasedBytes(vm);
    return bytes > leased ? bytes - static_cast<size_t>(leased) : 0;
}

// After a collection of the VM swept its buffers.
void leasesCollected(uint64_t vm, bool full)
{
    std::lock_guard guard(leaseLock());
    auto found = leases().find(vm);
    if (found == leases().end())
        return;
    found->second.collections++;
    found->second.untilNext = 0;
    if (full)
        found->second.untilFull = 0;
    forgetIfIdle(found);
}

// JSC may run a collection's begin and end phases on its collector thread, so
// every field is atomic. One collection runs at a time.
class RjsGcObserver final : public HeapObserver {
public:
    explicit RjsGcObserver(VM& vm) : m_vm(vm) { }

    void setLimit(uint64_t bytes) { m_limit.store(bytes, std::memory_order_release); }
    bool exceededLimit() const { return m_exceeded.load(std::memory_order_acquire); }

    void willGarbageCollect() final { m_start.store(nowMs(), std::memory_order_relaxed); }

    void didGarbageCollect(CollectionScope scope) final
    {
        double ms = std::max(nowMs() - m_start.load(std::memory_order_relaxed), 0.0);
        bool eden = scope == CollectionScope::Eden;
        auto& total = eden ? m_edenMs : m_fullMs;
        total.store(total.load(std::memory_order_relaxed) + ms, std::memory_order_relaxed);
        m_lastMs.store(ms, std::memory_order_relaxed);
        (eden ? m_edenCount : m_fullCount).fetch_add(1, std::memory_order_release);
        leasesCollected(m_vm.identifier().toUInt64(), !eden);
        auto limit = m_limit.load(std::memory_order_acquire);
        if (limit && withoutLeases(m_vm.heap.sizeAfterLastCollection(), m_vm.identifier().toUInt64()) > limit
            && !m_exceeded.exchange(true, std::memory_order_acq_rel))
            m_vm.notifyNeedTermination();
    }

    // The cells the last collection marked: their bytes (Heap::size() less the extra memory) and
    // their count. Both walk every block and change only with a collection, so they are kept until
    // the next one. Mutator thread, under the API lock.
    std::pair<size_t, size_t> marked(Heap& heap)
    {
        uint64_t collections = m_edenCount.load(std::memory_order_acquire) + m_fullCount.load(std::memory_order_acquire);
        if (!m_markedKnown || collections != m_markedAt) {
            m_marked = markedNow(heap);
            m_markedAt = collections;
            m_markedKnown = true;
        }
        return m_marked;
    }

    static std::pair<size_t, size_t> markedNow(Heap& heap)
    {
        size_t size = heap.size();
        size_t extra = heap.extraMemorySize();
        return { size > extra ? size - extra : 0, heap.objectCount() };
    }

    void read(RjsGcStats* out) const
    {
        out->edenCollections = m_edenCount.load(std::memory_order_relaxed);
        out->fullCollections = m_fullCount.load(std::memory_order_relaxed);
        out->edenMs = m_edenMs.load(std::memory_order_relaxed);
        out->fullMs = m_fullMs.load(std::memory_order_relaxed);
        out->lastMs = m_lastMs.load(std::memory_order_relaxed);
    }

private:
    static double nowMs() { return MonotonicTime::now().secondsSinceEpoch().milliseconds(); }

    VM& m_vm;
    std::atomic<uint64_t> m_limit { 0 };
    std::atomic<bool> m_exceeded { false };
    std::atomic<double> m_start { 0 };
    std::atomic<double> m_edenMs { 0 };
    std::atomic<double> m_fullMs { 0 };
    std::atomic<double> m_lastMs { 0 };
    std::atomic<uint64_t> m_edenCount { 0 };
    std::atomic<uint64_t> m_fullCount { 0 };
    bool m_markedKnown { false };
    uint64_t m_markedAt { 0 };
    std::pair<size_t, size_t> m_marked;
};

std::mutex& gcObserversLock()
{
    static std::mutex* lock = new std::mutex;
    return *lock;
}

// By VM identifier, which no later VM reuses as it can reuse the VM's address.
std::unordered_map<uint64_t, RjsGcObserver*>& gcObservers()
{
    static auto* observers = new std::unordered_map<uint64_t, RjsGcObserver*>;
    return *observers;
}

// Under the VM's lock.
void observe(VM& vm)
{
    std::lock_guard guard(gcObserversLock());
    auto& observers = gcObservers();
    uint64_t id = vm.identifier().toUInt64();
    if (!observers.contains(id)) {
        auto* observer = new RjsGcObserver(vm);
        vm.heap.addObserver(observer);
        observers.emplace(id, observer);
    }
}

} // namespace

// Starts (on=1) or stops (on=0) counting the collections of `g`'s VM. A stopped
// observer stays registered and allocated: a collection under way on the
// collector thread may be calling it, and removing it would race that.
extern "C" void rjs_gc_observe(void* g, int32_t on)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    if (on) {
        observe(vm);
        return;
    }
    std::lock_guard guard(gcObserversLock());
    gcObservers().erase(vm.identifier().toUInt64());
}

extern "C" uint32_t rjs_source_features()
{
    return (Options::useJIT() ? 1u : 0u) | (Options::useWasm() ? 2u : 0u);
}

extern "C" int32_t rjs_agent_set_heap_limit(void* g, uint64_t bytes)
{
    auto id = G(g)->vm().identifier().toUInt64();
    std::lock_guard guard(gcObserversLock());
    auto found = gcObservers().find(id);
    if (found == gcObservers().end())
        return RJS_BAD_ARG;
    found->second->setLimit(bytes);
    return RJS_OK;
}

extern "C" int32_t rjs_agent_exceeded_heap_limit(void* g)
{
    auto id = G(g)->vm().identifier().toUInt64();
    std::lock_guard guard(gcObserversLock());
    auto found = gcObservers().find(id);
    return found != gcObservers().end() && found->second->exceededLimit();
}

extern "C" void rjs_gc_stats(void* g, RjsGcStats* out)
{
    VM& vm = G(g)->vm();
    *out = {};
    out->ramSize = WTF::ramSize();
    std::lock_guard guard(gcObserversLock());
    auto& observers = gcObservers();
    if (auto found = observers.find(vm.identifier().toUInt64()); found != observers.end())
        found->second->read(out);
}

struct RjsHeapUsage {
    uint64_t size;
    uint64_t capacity;
    uint64_t extraMemory;
    uint64_t arrayBuffers;
    uint64_t objectCount;
    uint64_t protectedObjectCount;
};

// rjs_heap_stats without the global object count, which visits every live cell, and with the
// marked cells kept from one collection to the next: cheap enough to poll.
extern "C" void rjs_heap_usage(void* g, RjsHeapUsage* out)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    std::pair<size_t, size_t> marked;
    {
        std::lock_guard guard(gcObserversLock());
        auto& observers = gcObservers();
        auto found = observers.find(vm.identifier().toUInt64());
        marked = found != observers.end() ? found->second->marked(vm.heap) : RjsGcObserver::markedNow(vm.heap);
    }
    uint64_t id = vm.identifier().toUInt64();
    size_t extra = withoutLeases(vm.heap.extraMemorySize(), id);
    out->size = marked.first + extra;
    out->capacity = vm.heap.capacity();
    out->extraMemory = extra;
    out->arrayBuffers = withoutLeases(vm.heap.arrayBufferSize(), id);
    out->objectCount = marked.second;
    out->protectedObjectCount = vm.heap.protectedObjectCount();
}

extern "C" void rjs_report_extra_memory(void* g, uint64_t bytes)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    vm.heap.deprecatedReportExtraMemory(static_cast<size_t>(bytes));
}

// ---------------------------------------------------------------------------
// Eval
// ---------------------------------------------------------------------------

static int32_t evalCommon(JSGlobalObject* g, const WTF::String& code, const WTF::String& file, uint64_t* out)
{
    VM& vm = g->vm();
    RjsLock lock(vm);
    if (forbidsExecution(vm, out))
        return RJS_EXCEPTION;
    auto source = makeSource(code, SourceOrigin(), SourceTaintedOrigin::Untainted, file);
    NakedPtr<Exception> exc;
    JSValue result = evaluate(g, source, jsUndefined(), exc);
    if (exc) {
        if (out)
            *out = JSValue::encode(exc->value());
        return RJS_EXCEPTION;
    }
    if (out)
        *out = JSValue::encode(result);
    return RJS_OK;
}

extern "C" int32_t rjs_eval16(void* g, const char16_t* src, size_t len, const char16_t* url, size_t urlLen, uint64_t* out)
{
    WTF::String code(std::span<const char16_t> { src, len });
    WTF::String file = urlLen ? WTF::String(std::span<const char16_t> { url, urlLen }) : WTF::String();
    return evalCommon(G(g), code, file, out);
}

extern "C" int32_t rjs_eval8(void* g, const char* src, size_t len, const char* url, size_t urlLen, uint64_t* out)
{
    WTF::String code = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(src), len });
    WTF::String file = urlLen
        ? WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(url), urlLen })
        : WTF::String();
    return evalCommon(G(g), code, file, out);
}

namespace {
using ResolveModule = uint64_t (*)(void*, uint64_t, uint64_t, bool);
using FetchModule = void (*)(void*, uint64_t, uint64_t, uint64_t);
using ModuleMeta = void (*)(void*, uint64_t, uint64_t);
using ReportException = void (*)(void*, uint64_t);
struct ModuleMethods : GlobalObjectMethodTable {
    ResolveModule resolve;
    FetchModule fetch;
    ModuleMeta meta;
    ReportException report;
};

void reportForContext(JSGlobalObject* global, Exception* exception)
{
    static_cast<const ModuleMethods*>(global->globalObjectMethodTable())->report(global, JSValue::encode(exception->value()));
}

Identifier resolveForContext(JSGlobalObject* global, JSModuleLoader*, JSValue name, JSValue referrer, RefPtr<ScriptFetcher>, bool useImportMap)
{
    auto* hooks = static_cast<const ModuleMethods*>(global->globalObjectMethodTable());
    auto result = JSValue::decode(hooks->resolve(global, JSValue::encode(name), JSValue::encode(referrer), useImportMap));
    return result.isString() ? result.toPropertyKey(global) : Identifier();
}

JSPromise* fetchForContext(JSGlobalObject* global, JSModuleLoader*, JSValue key, const String& referrer, RefPtr<ScriptFetchParameters> parameters, RefPtr<ScriptFetcher>)
{
    auto& vm = global->vm();
    auto* promise = JSPromise::create(vm, global->promiseStructure());
    if (parameters && parameters->type() != ScriptFetchParameters::None && parameters->type() != ScriptFetchParameters::JavaScript)
        promise->reject(vm, createTypeError(global, "This loader only supplies JavaScript modules"_s));
    else
        static_cast<const ModuleMethods*>(global->globalObjectMethodTable())->fetch(global, JSValue::encode(key), JSValue::encode(jsString(vm, referrer)), JSValue::encode(promise));
    return promise;
}

JSObject* metaForContext(JSGlobalObject* global, JSModuleLoader*, JSValue key, JSModuleRecord*, RefPtr<ScriptFetcher>)
{
    auto* meta = constructEmptyObject(global->vm(), global->nullPrototypeObjectStructure());
    static_cast<const ModuleMethods*>(global->globalObjectMethodTable())->meta(global, JSValue::encode(key), JSValue::encode(meta));
    return meta;
}

JSPromise* importForContext(JSGlobalObject* global, JSModuleLoader*, JSString* name, RefPtr<ScriptFetchParameters> parameters, const SourceOrigin& referrer, bool deferred)
{
    return importModule(global, name->toIdentifier(global), Identifier::fromString(global->vm(), referrer.string()), WTF::move(parameters), nullptr, deferred);
}
}

extern "C" void* rjs_create_loader_context(ResolveModule resolve, FetchModule fetch, ModuleMeta meta, ReportException report)
{
    Ref<VM> vm = VM::createContextGroup();
    JSLockHolder lock(vm.ptr());
    static const ModuleMethods methods { {
        &JSGlobalObject::supportsRichSourceInfo, &JSGlobalObject::shouldInterruptScript,
        &JSGlobalObject::javaScriptRuntimeFlags, &JSGlobalObject::shouldInterruptScriptBeforeTimeout,
        nullptr, importForContext, resolveForContext, fetchForContext, metaForContext, nullptr,
        &JSGlobalObject::promiseRejectionTracker, reportForContext,
        &JSGlobalObject::currentScriptExecutionOwner, &JSGlobalObject::scriptExecutionStatus,
        &JSGlobalObject::reportViolationForUnsafeEval, nullptr, nullptr, nullptr,
        &JSGlobalObject::deriveShadowRealmGlobalObject, &JSGlobalObject::codeForEval,
        &JSGlobalObject::canCompileStrings, &JSGlobalObject::trustedScriptStructure,
    }, resolve, fetch, meta, report };
    if (resolve != methods.resolve || fetch != methods.fetch || meta != methods.meta || report != methods.report)
        return nullptr;
    auto* global = JSGlobalObject::createWithCustomMethodTable(vm.get(),
        JSGlobalObject::createStructure(vm.get(), jsNull()), &methods);
    return const_cast<OpaqueJSContext*>(JSGlobalContextRetain(toGlobalRef(global)));
}

extern "C" void rjs_resolve_module_source(void* context, uint64_t promise, const char* text, size_t length, const char* url, size_t urlLength)
{
    auto* global = G(context);
    auto& vm = global->vm();
    RjsLock lock(vm);
    auto source = String::fromUTF8(std::span { reinterpret_cast<const char8_t*>(text), length });
    auto name = String::fromUTF8(std::span { reinterpret_cast<const char8_t*>(url), urlLength });
    auto* code = JSSourceCode::create(vm, makeSource(source, SourceOrigin(URL { name }), SourceTaintedOrigin::Untainted, name, TextPosition(), SourceProviderSourceType::Module));
    uncheckedDowncast<JSPromise>(JSValue::decode(promise))->resolve(global, vm, code);
}

// Register a dev module under its versioned key without executing it. JSC links cycles and awaits dependencies.
extern "C" int32_t rjs_provide_module(void* global, const char* src, size_t len, const char* url, size_t urlLen, uint64_t* out)
{
    auto* g = G(global);
    auto& vm = g->vm();
    RjsLock lock(vm);
    auto code = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(src), len });
    auto key = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(url), urlLen });
    g->moduleLoader()->provideFetch(g, Identifier::fromString(vm, key), ScriptFetchParameters::Type::JavaScript,
        makeSource(code, SourceOrigin(URL { key }), SourceTaintedOrigin::Untainted, key, TextPosition(), SourceProviderSourceType::Module));
    return takeException(vm, out) ? RJS_EXCEPTION : RJS_OK;
}

extern "C" void rjs_forget_module(void* global, const char* url, size_t urlLen)
{
    auto* g = G(global);
    RjsLock lock(g->vm());
    auto key = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(url), urlLen });
    g->moduleLoader()->removeEntry(Identifier::fromString(g->vm(), key));
}

extern "C" int32_t rjs_import_module(void* global, const char* url, size_t urlLen, uint64_t* out)
{
    auto* g = G(global);
    auto& vm = g->vm();
    RjsLock lock(vm);
    if (forbidsExecution(vm, out))
        return RJS_EXCEPTION;
    auto key = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(url), urlLen });
    auto* promise = g->moduleLoader()->requestImportModuleForKey(g, Identifier::fromString(vm, key), Identifier(), nullptr, nullptr);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    *out = JSValue::encode(promise);
    return RJS_OK;
}

extern "C" int32_t rjs_load_module(void* global, const char* url, size_t len, uint64_t* out)
{
    auto* g = G(global);
    auto& vm = g->vm();
    RjsLock lock(vm);
    if (forbidsExecution(vm, out))
        return RJS_EXCEPTION;
    auto key = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(url), len });
    auto* promise = loadAndEvaluateModule(g, key, ScriptFetchParameters::create(ScriptFetchParameters::Type::JavaScript), nullptr);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    *out = JSValue::encode(promise);
    return RJS_OK;
}

extern "C" int32_t rjs_module_namespace(void* global, const char* url, size_t len, uint64_t* out)
{
    auto* g = G(global);
    auto& vm = g->vm();
    RjsLock lock(vm);
    if (forbidsExecution(vm, out))
        return RJS_EXCEPTION;
    auto key = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(url), len });
    auto* entry = g->moduleLoader()->registryEntry(Identifier::fromString(vm, key));
    if (!entry || !entry->record())
        return RJS_BAD_ARG;
    auto* object = entry->record()->moduleNamespaceObject(g);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    *out = JSValue::encode(object);
    return RJS_OK;
}

// A cache is an optimisation of this source, never another
// program. The Rust layer admits only caches generated here or explicitly
// imported from a trusted local artifact after identity/integrity checks.
class RjsCachedSourceProvider final : public StringSourceProvider {
public:
    static Ref<RjsCachedSourceProvider> create(const WTF::String& code, WTF::String file, SourceProviderSourceType type, Ref<CachedBytecode>&& bytecode)
    {
        return adoptRef(*new RjsCachedSourceProvider(code, WTF::move(file), type, WTF::move(bytecode)));
    }

    RefPtr<CachedBytecode> cachedBytecode() const final
    {
        m_wasRead = true;
        return m_bytecode.ptr();
    }
    void didGenerateUnlinkedCodeBlock(VM&, const SourceCodeKey&, UnlinkedCodeBlock*) const final
    {
        m_wasGenerated = true;
    }
    bool wasUsed() const { return m_wasRead && !m_wasGenerated && Options::useCodeCache(); }

private:
    RjsCachedSourceProvider(const WTF::String& code, WTF::String file, SourceProviderSourceType type, Ref<CachedBytecode>&& bytecode)
        : StringSourceProvider(code, type == SourceProviderSourceType::Module ? SourceOrigin(URL { file }) : SourceOrigin(), SourceTaintedOrigin::Untainted, WTF::String(file), TextPosition(), type)
        , m_bytecode(WTF::move(bytecode))
    {
    }

    Ref<CachedBytecode> m_bytecode;
    mutable bool m_wasRead { false };
    mutable bool m_wasGenerated { false };
};

extern "C" uint32_t rjs_bytecode_cache_version()
{
    return computeJSCBytecodeCacheVersion();
}

// Snapshot all effective options instead of guessing which JSC flag a future
// engine revision will add to its bytecode format. The caller hashes the text.
extern "C" size_t rjs_bytecode_cache_options(void* g, uint8_t* destination, size_t capacity)
{
    RjsLock lock(G(g)->vm());
    WTF::StringBuilder builder;
    Options::dumpAllOptionsInALine(builder);
    auto options = makeUTF8CString(builder.toString());
    if (destination && capacity >= options.length())
        std::memcpy(destination, options.data(), options.length());
    return options.length();
}

// The handle owns the encoded payload until rjs_bytecode_free. It contains no
// borrowed Rust memory; the bytes can be copied before releasing the handle.
extern "C" int32_t rjs_bytecode_generate_for_source(void* global, const char* src, size_t len, const char* url, size_t urlLen,
    uint32_t module, uint32_t functionDepth, void** handle, const uint8_t** bytes, size_t* byteLength, uint64_t* out)
{
    if (!global || !handle || !bytes || !byteLength || (!src && len) || (!url && urlLen))
        return RJS_BAD_ARG;
    *handle = nullptr;
    *bytes = nullptr;
    *byteLength = 0;
    auto* g = G(global);
    VM& vm = g->vm();
    RjsLock lock(vm);
    auto code = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(src), len });
    auto file = urlLen ? WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(url), urlLen }) : WTF::String();
    auto source = makeSource(code, module ? SourceOrigin(URL { file }) : SourceOrigin(), SourceTaintedOrigin::Untainted,
        file, TextPosition(), module ? SourceProviderSourceType::Module : SourceProviderSourceType::Program);
    ParserError parserError;
    UnlinkedCodeBlock* block;
    if (module)
        block = recursivelyGenerateUnlinkedCodeBlockForModuleProgram(vm, source, StrictModeLexicallyScopedFeature,
            JSParserScriptMode::Module, { }, parserError, EvalContextType::None, functionDepth, OptimizeBytecode::No);
    else
        block = recursivelyGenerateUnlinkedCodeBlockForProgram(vm, source, NoLexicallyScopedFeatures,
            JSParserScriptMode::Classic, { }, parserError, EvalContextType::None, functionDepth, OptimizeBytecode::No);
    if (parserError.isValid()) {
        if (out)
            *out = JSValue::encode(parserError.toErrorObject(g, source));
        return RJS_EXCEPTION;
    }
    if (!block)
        return RJS_BAD_ARG;
    Strong<UnlinkedCodeBlock> rootedBlock(vm, block);
    auto key = module ? sourceCodeKeyForSerializedModule(vm, source) : sourceCodeKeyForSerializedProgram(vm, source);
    auto bytecode = encodeCodeBlock(vm, key, block, nullptr, BytecodeCacheUpdatable::No);
    if (!bytecode)
        return RJS_BAD_ARG;
    *bytes = bytecode->span().data();
    *byteLength = bytecode->size();
    *handle = bytecode.leakRef();
    return RJS_OK;
}

extern "C" void rjs_bytecode_free(void* handle)
{
    if (handle)
        static_cast<CachedBytecode*>(handle)->deref();
}

// 1 when `src` (UTF-8) is not a valid classic script but is a valid module.
extern "C" int32_t rjs_parses_only_as_module(void* global, const char* src, size_t len)
{
    if (!global || (!src && len))
        return 0;
    auto* g = G(global);
    VM& vm = g->vm();
    RjsLock lock(vm);
    auto code = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(src), len });
    ParserError classicError;
    if (checkSyntax(vm, makeSource(code, SourceOrigin(), SourceTaintedOrigin::Untainted), classicError))
        return 0;
    auto name = WTF::String("redjs:module-check"_s);
    ParserError moduleError;
    bool module = checkModuleSyntax(g, makeSource(code, SourceOrigin(URL { name }), SourceTaintedOrigin::Untainted, name, TextPosition(), SourceProviderSourceType::Module), moduleError);
    takeException(vm, nullptr);
    return module ? 1 : 0;
}

extern "C" int32_t rjs_eval8_cached_for_source(void* global, const char* src, size_t len, const char* url, size_t urlLen,
    uint32_t module, const uint8_t* bytes, size_t byteLength, uint32_t* used, uint64_t* out)
{
    if (!global || !used || (!src && len) || (!url && urlLen) || (!bytes && byteLength))
        return RJS_BAD_ARG;
    *used = 0;
    auto* g = G(global);
    VM& vm = g->vm();
    RjsLock lock(vm);
    if (forbidsExecution(vm, out))
        return RJS_EXCEPTION;
    auto code = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(src), len });
    auto file = urlLen ? WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(url), urlLen }) : WTF::String();
    auto evaluateModule = [&](SourceCode source) {
        // A reload in the same realm gets fresh bindings for this URL. Replacing its registry entry
        // also lets JSC collect the previous graph when nothing in the application still uses it.
        auto key = Identifier::fromString(vm, file);
        auto* loader = g->moduleLoader();
        loader->removeEntry(key);
        loader->provideFetch(g, key, ScriptFetchParameters::Type::JavaScript, WTF::move(source));
        if (takeException(vm, out))
            return RJS_EXCEPTION;
        auto* promise = loadAndEvaluateModule(g, file, ScriptFetchParameters::create(ScriptFetchParameters::Type::JavaScript), nullptr);
        if (takeException(vm, out))
            return RJS_EXCEPTION;
        if (out)
            *out = JSValue::encode(promise);
        return RJS_OK;
    };
    auto fromSource = [&] {
        if (module)
            return evaluateModule(makeSource(code, SourceOrigin(URL { file }), SourceTaintedOrigin::Untainted,
                file, TextPosition(), SourceProviderSourceType::Module));
        return evalCommon(g, code, file, out);
    };
    if (!byteLength)
        return fromSource();

    // JSC may decode nested functions after eval returns, or keep pointers into
    // its decoder. Give CachedBytecode ownership, never promise persistence of
    // a caller's slice. Its destructor follows the last decoder's lifetime.
    auto* copy = static_cast<uint8_t*>(std::malloc(byteLength));
    if (!copy)
        return fromSource();
    std::memcpy(copy, bytes, byteLength);
    auto bytecode = CachedBytecode::create(std::span<uint8_t> { copy, byteLength },
        [] (const void* address) { std::free(const_cast<void*>(address)); }, { });
    // Bun omits source text from its cache. Its provider-less
    // isCachedBytecodeStillValid() intentionally rejects such payloads. The
    // ordinary CodeCache decoder receives this runtime provider, validates the
    // format/source key, and falls back to parsing before any execution.
    auto provider = RjsCachedSourceProvider::create(code, file, module ? SourceProviderSourceType::Module : SourceProviderSourceType::Program, WTF::move(bytecode));
    SourceCode cachedSource(provider.copyRef());
    if (module) {
        auto status = evaluateModule(WTF::move(cachedSource));
        // Linking and the bytecode lookup happen in the loader's microtasks.
        if (status != RJS_OK)
            return status;
        if (isRealm(g)) {
            status = rjs_realm_drain(g);
            if (status != RJS_OK) {
                if (out)
                    *out = status == RJS_EXCEPTION ? JSValue::encode(vm.ensureTerminationException()->value()) : JSValue::encode(jsUndefined());
                return status;
            }
        } else
            vm.drainMicrotasks();
        *used = provider->wasUsed();
        return status;
    }
    NakedPtr<Exception> exception;
    auto result = evaluate(g, cachedSource, jsUndefined(), exception);
    *used = provider->wasUsed() ? 1 : 0;
    // An exception is an executed program's result. Never fall back here: it
    // would repeat any effects performed before the throw.
    if (out)
        *out = JSValue::encode(exception ? exception->value() : result);
    return exception ? RJS_EXCEPTION : RJS_OK;
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

// Mirrored in ffi.rs / C#.
enum RjsKind : uint32_t {
    RJS_KIND_UNDEFINED = 0,
    RJS_KIND_NULL = 1,
    RJS_KIND_BOOL = 2,
    RJS_KIND_INT32 = 3,
    RJS_KIND_DOUBLE = 4,
    RJS_KIND_STRING = 5,
    RJS_KIND_SYMBOL = 6,
    RJS_KIND_BIGINT = 7,
    RJS_KIND_OBJECT = 8,
    RJS_KIND_FUNCTION = 9,
    RJS_KIND_ARRAY = 10,
    RJS_KIND_TYPEDARRAY = 11,
    RJS_KIND_ARRAYBUFFER = 12,
    RJS_KIND_PROMISE = 13,
};

extern "C" uint32_t rjs_kind(void* g, uint64_t v)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    JSValue val = JSValue::decode(v);
    if (val.isUndefined() || !v) return RJS_KIND_UNDEFINED;
    if (val.isNull()) return RJS_KIND_NULL;
    if (val.isBoolean()) return RJS_KIND_BOOL;
    if (val.isInt32()) return RJS_KIND_INT32;
    if (val.isNumber()) return RJS_KIND_DOUBLE;
    if (val.isString()) return RJS_KIND_STRING;
    if (val.isSymbol()) return RJS_KIND_SYMBOL;
    if (val.isBigInt()) return RJS_KIND_BIGINT;
    if (!val.isObject()) return RJS_KIND_OBJECT; // other cells: treat as object
    if (dynamicDowncast<JSArrayBufferView>(val)) return RJS_KIND_TYPEDARRAY;
    if (dynamicDowncast<JSArrayBuffer>(val)) return RJS_KIND_ARRAYBUFFER;
    if (dynamicDowncast<JSPromise>(val)) return RJS_KIND_PROMISE;
    if (isJSArray(val)) return RJS_KIND_ARRAY;
    if (val.isCallable()) return RJS_KIND_FUNCTION;
    return RJS_KIND_OBJECT;
}

extern "C" int32_t rjs_to_number(void* g, uint64_t v, double* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    double d = JSValue::decode(v).toNumber(go);
    uint64_t exc = 0;
    if (takeException(vm, &exc))
        return RJS_EXCEPTION;
    *out = d;
    return RJS_OK;
}

// ToNumber that hands back what it threw (rjs_to_number swallows it), for the
// WebIDL conversions whose exceptions must reach the caller unchanged.
extern "C" int32_t rjs_to_number_x(void* g, uint64_t v, double* out, uint64_t* exc)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    double d = JSValue::decode(v).toNumber(go);
    if (takeException(vm, exc))
        return RJS_EXCEPTION;
    *out = d;
    return RJS_OK;
}

extern "C" int32_t rjs_to_string(void* g, uint64_t v, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSString* s = JSValue::decode(v).toString(go);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    *out = JSValue::encode(JSValue(s));
    return RJS_OK;
}

extern "C" int32_t rjs_to_boolean(void* g, uint64_t v)
{
    JSGlobalObject* go = G(g);
    RjsLock lock(go->vm());
    return JSValue::decode(v).toBoolean(go) ? 1 : 0;
}

extern "C" int32_t rjs_strict_equals(void* g, uint64_t a, uint64_t b)
{
    JSGlobalObject* go = G(g);
    RjsLock lock(go->vm());
    return JSValue::strictEqual(go, JSValue::decode(a), JSValue::decode(b)) ? 1 : 0;
}

// ---------------------------------------------------------------------------
// Strings
// ---------------------------------------------------------------------------

extern "C" bool rjs_validate_utf8(const char* src, size_t len)
{
    return simdutf::validate_utf8(src, len);
}

extern "C" size_t rjs_utf16_length(const char* src, size_t len)
{
    return simdutf::utf16_length_from_utf8(src, len);
}

extern "C" size_t rjs_utf8_to_utf16(const char* src, size_t len, char16_t* dst)
{
    return simdutf::convert_valid_utf8_to_utf16(src, len, dst);
}

extern "C" size_t rjs_utf16_to_utf8(const char16_t* src, size_t len, char* dst)
{
    return simdutf::convert_utf16_to_utf8(src, len, dst);
}

extern "C" int32_t rjs_string16(void* g, const char16_t* p, size_t len, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    if (!len) {
        *out = JSValue::encode(jsEmptyString(vm));
        return RJS_OK;
    }
    auto text = WTF::StringImpl::create8BitIfPossible(std::span<const char16_t> { p, len });
    *out = JSValue::encode(jsString(vm, WTF::String(WTF::move(text))));
    return RJS_OK;
}

extern "C" int32_t rjs_string8(void* g, const char* p, size_t len, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    if (!len) {
        *out = JSValue::encode(jsEmptyString(vm));
        return RJS_OK;
    }
    auto s = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(p), len });
    if (s.isNull())
        return RJS_BAD_ARG; // invalid UTF-8
    *out = JSValue::encode(jsString(vm, s));
    return RJS_OK;
}

struct RjsStr {
    const void* ptr;
    uint32_t len;
    uint32_t is8bit; // 1 => Latin-1 bytes, 0 => UTF-16 code units
};

extern "C" int32_t rjs_string_info(void* g, uint64_t v, RjsStr* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue val = JSValue::decode(v);
    if (!val.isString())
        return RJS_BAD_ARG;
    auto held = asString(val)->value(go); // resolves ropes; result owned by the JSString cell
    if (takeException(vm, nullptr))
        return RJS_EXCEPTION;
    const WTF::String& w = held;
    auto* impl = w.impl();
    if (!impl || !impl->length()) {
        out->ptr = nullptr;
        out->len = 0;
        out->is8bit = 1;
        return RJS_OK;
    }
    out->len = impl->length();
    if (impl->is8Bit()) {
        out->is8bit = 1;
        out->ptr = impl->span8().data();
    } else {
        out->is8bit = 0;
        out->ptr = impl->span16().data();
    }
    return RJS_OK;
}

// ---------------------------------------------------------------------------
// Atoms (interned property names)
// ---------------------------------------------------------------------------

extern "C" void* rjs_atom16(void* g, const char16_t* p, size_t len)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    return new Identifier(Identifier::fromString(vm, WTF::String(std::span<const char16_t> { p, len })));
}

extern "C" void* rjs_atom8(void* g, const char* p, size_t len)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    auto s = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(p), len });
    if (s.isNull())
        return nullptr;
    return new Identifier(Identifier::fromString(vm, s));
}

extern "C" void rjs_atom_free(void* g, void* atom)
{
    // Identifier destruction derefs an ATOM StringImpl, which must be removed
    // from the owning VM's atom table — and WTF resolves that table through a
    // thread-local that JSLock swaps to the VM's on acquire. Freeing without
    // the lock hits the wrong table and fastfails in AtomStringImpl::remove.
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    delete static_cast<Identifier*>(atom);
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

// A terminated agent still answers reads of plain values, which its teardown makes. False for a
// property that needs script to answer.
static bool getWithoutScript(JSGlobalObject* go, JSValue base, PropertyName name, JSValue& value)
{
    VM& vm = go->vm();
    if (!base.isObject())
        return false;
    PropertySlot slot(base, PropertySlot::InternalMethodType::VMInquiry, &vm);
    bool found = asObject(base)->getPropertySlot(go, name, slot);
    if (takeException(vm, nullptr) || slot.isTaintedByOpaqueObject() || (found && !slot.isValue()))
        return false;
    value = found ? slot.getValue(go, name) : jsUndefined();
    return true;
}

extern "C" int32_t rjs_get(void* g, uint64_t base, void* atom, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    if (vm.executionForbidden()) [[unlikely]] {
        JSValue value;
        if (!getWithoutScript(go, JSValue::decode(base), *static_cast<Identifier*>(atom), value)) {
            forbidsExecution(vm, out);
            return RJS_EXCEPTION;
        }
        *out = JSValue::encode(value);
        return RJS_OK;
    }
    JSValue r = JSValue::decode(base).get(go, *static_cast<Identifier*>(atom));
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    *out = JSValue::encode(r);
    return RJS_OK;
}

// A read that throws comes back as undefined, as rjs_get callers that ignore the status see it.
extern "C" int32_t rjs_get_many(void* g, uint64_t base, void* const* atoms, size_t n, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue b = JSValue::decode(base);
    if (!b.isObject())
        return RJS_BAD_ARG;
    for (size_t i = 0; i < n; ++i) {
        if (vm.executionForbidden()) [[unlikely]] {
            JSValue value;
            out[i] = JSValue::encode(getWithoutScript(go, b, *static_cast<Identifier*>(atoms[i]), value) ? value : jsUndefined());
            continue;
        }
        JSValue r = b.get(go, *static_cast<Identifier*>(atoms[i]));
        out[i] = takeException(vm, nullptr) ? JSValue::encode(jsUndefined()) : JSValue::encode(r);
    }
    return RJS_OK;
}

// base[atoms[0]][atoms[1]]…; RJS_BAD_ARG when a step's base is not an object.
extern "C" int32_t rjs_get_path(void* g, uint64_t base, void* const* atoms, size_t n, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue v = JSValue::decode(base);
    for (size_t i = 0; i < n; ++i) {
        if (!v.isObject())
            return RJS_BAD_ARG;
        if (vm.executionForbidden()) [[unlikely]] {
            if (!getWithoutScript(go, v, *static_cast<Identifier*>(atoms[i]), v)) {
                forbidsExecution(vm, out);
                return RJS_EXCEPTION;
            }
            continue;
        }
        v = v.get(go, *static_cast<Identifier*>(atoms[i]));
        if (takeException(vm, out))
            return RJS_EXCEPTION;
    }
    *out = JSValue::encode(v);
    return RJS_OK;
}

extern "C" int32_t rjs_define_many(void* g, uint64_t obj, void* const* atoms, const uint64_t* vals, size_t n, uint32_t attrs)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return RJS_BAD_ARG;
    JSObject* o = asObject(base);
    unsigned a = mapAttributes(attrs);
    for (size_t i = 0; i < n; ++i)
        o->putDirect(vm, *static_cast<Identifier*>(atoms[i]), JSValue::decode(vals[i]), a);
    return RJS_OK;
}

extern "C" int32_t rjs_set(void* g, uint64_t obj, void* atom, uint64_t val)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return RJS_BAD_ARG;
    JSObject* o = asObject(base);
    PutPropertySlot slot(base, false);
    o->methodTable()->put(o, go, *static_cast<Identifier*>(atom), JSValue::decode(val), slot);
    if (takeException(vm, nullptr))
        return RJS_EXCEPTION;
    return RJS_OK;
}

extern "C" int32_t rjs_define(void* g, uint64_t obj, void* atom, uint64_t val, uint32_t attrs)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return RJS_BAD_ARG;
    asObject(base)->putDirect(vm, *static_cast<Identifier*>(atom), JSValue::decode(val), mapAttributes(attrs));
    return RJS_OK;
}

extern "C" int32_t rjs_get_index(void* g, uint64_t base, uint32_t index, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue r = JSValue::decode(base).get(go, index);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    *out = JSValue::encode(r);
    return RJS_OK;
}

extern "C" int32_t rjs_set_index(void* g, uint64_t obj, uint32_t index, uint64_t val)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return RJS_BAD_ARG;
    JSObject* o = asObject(base);
    o->methodTable()->putByIndex(o, go, index, JSValue::decode(val), false);
    if (takeException(vm, nullptr))
        return RJS_EXCEPTION;
    return RJS_OK;
}

extern "C" int32_t rjs_has(void* g, uint64_t obj, void* atom)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return -2;
    bool r = asObject(base)->hasProperty(go, *static_cast<Identifier*>(atom));
    if (takeException(vm, nullptr))
        return -1;
    return r ? 1 : 0;
}

// A Wasm shared memory has this prototype even when the global has no SharedArrayBuffer property.
extern "C" int32_t rjs_hide_shared_buffer_constructor(void* g)
{
    auto* global = G(g);
    VM& vm = global->vm();
    RjsLock lock(vm);
    auto* proto = global->arrayBufferPrototype(ArrayBufferSharingMode::Shared);
    bool removed = proto->deleteProperty(global, vm.propertyNames->constructor);
    return removed && !takeException(vm, nullptr) ? RJS_OK : RJS_BAD_ARG;
}

extern "C" int32_t rjs_delete(void* g, uint64_t obj, void* atom)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return -2;
    bool r = asObject(base)->deleteProperty(go, *static_cast<Identifier*>(atom));
    if (takeException(vm, nullptr))
        return -1;
    return r ? 1 : 0;
}

// ---------------------------------------------------------------------------
// Objects / arrays / functions / calls
// ---------------------------------------------------------------------------

extern "C" int32_t rjs_object_create(void* g, uint64_t proto, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue protoVal = JSValue::decode(proto);
    JSObject* o;
    if (protoVal.isObject())
        o = constructEmptyObject(go, asObject(protoVal));
    else if (protoVal.isNull())
        // Object.create(null). The (globalObject, prototype) overload asks the
        // structure cache for a prototype it then dereferences — a null one
        // fastfails; the realm keeps a structure for exactly this.
        o = constructEmptyObject(vm, go->nullPrototypeObjectStructure());
    else
        o = constructEmptyObject(go);
    *out = JSValue::encode(JSValue(o));
    return RJS_OK;
}

extern "C" int32_t rjs_array_create(void* g, uint32_t len, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSArray* a = constructEmptyArray(go, nullptr, len);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    *out = JSValue::encode(JSValue(a));
    return RJS_OK;
}

extern "C" int32_t rjs_array_length(void* g, uint64_t v, uint32_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue val = JSValue::decode(v);
    if (isJSArray(val)) {
        *out = downcast<JSArray>(val)->length();
        return RJS_OK;
    }
    if (!val.isObject())
        return RJS_BAD_ARG;
    JSValue lenVal = val.get(go, vm.propertyNames->length);
    uint32_t len = lenVal.toUInt32(go);
    if (takeException(vm, nullptr))
        return RJS_EXCEPTION;
    *out = len;
    return RJS_OK;
}

// `sysvFn` must follow the JSC host-call convention for this build:
// EncodedJSValue (SysV x64) fn(JSGlobalObject*, CallFrame*).
// Rust/Zig can produce these directly; C# goes through the trampoline pool.
extern "C" int32_t rjs_function_create(void* g, const char16_t* name, size_t nameLen, uint32_t arity, void* sysvFn, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    using RawHostFn = EncodedJSValue(JSC_HOST_CALL_ATTRIBUTES*)(JSGlobalObject*, CallFrame*);
    WTF::String n = nameLen ? WTF::String(std::span<const char16_t> { name, nameLen }) : WTF::String();
    JSFunction* f = JSFunction::create(vm, go, arity, n, reinterpret_cast<RawHostFn>(sysvFn), ImplementationVisibility::Public);
    *out = JSValue::encode(JSValue(f));
    return RJS_OK;
}

extern "C" void rjs_on_collect(void* g, uint64_t object, size_t index, void (*done)(size_t))
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    vm.heap.addFinalizer(JSValue::decode(object).asCell(), [index, done](JSCell*) { done(index); });
}

#include <JavaScriptCore/JSWeakObjectMapRefInternal.h>
#include <JavaScriptCore/WeakGCMapInlines.h>

extern "C" void* rjs_global_weak_object_map(void* g, void* data, JSWeakMapDestroyedCallback destroyed)
{
    auto* global = G(g);
    auto& vm = global->vm();
    RjsLock lock(vm);
    auto map = OpaqueJSWeakObjectMap::create(vm, data, destroyed);
    auto* borrowed = map.ptr();
    // The heap tracks the weak table for GC but does not own its creation reference.
    vm.heap.addFinalizer(global, [owner = WTF::move(map)](JSCell*) { });
    return borrowed;
}

struct RjsProfileFunctionInfo {
    uint32_t line;
    uint32_t column;
    uint32_t nameLen;
    uint32_t urlLen;
    char name[192];
    char url[768];
};

// Executable metadata avoids observable function.name/displayName getters.
extern "C" int32_t rjs_profile_function_info(void* g, uint64_t value, RjsProfileFunctionInfo* out)
{
    if (!g || !out)
        return 0;
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSFunction* function = dynamicDowncast<JSFunction>(JSValue::decode(value));
    if (!function)
        return 0;
    std::memset(out, 0, sizeof(*out));
    auto copy = [](const String& value, char* destination, size_t capacity) -> uint32_t {
        auto bytes = makeUTF8CString(value);
        size_t length = bytes.length() < capacity ? bytes.length() : capacity;
        if (length)
            std::memcpy(destination, bytes.data(), length);
        return static_cast<uint32_t>(length);
    };
    if (function->isHostFunction()) {
        auto* executable = static_cast<NativeExecutable*>(function->executable());
        out->nameLen = copy(executable->name(), out->name, sizeof(out->name));
    } else {
        FunctionExecutable* executable = function->jsExecutable();
        out->nameLen = copy(executable->nameWithoutGC(), out->name, sizeof(out->name));
        if (!executable->source().isNull() && executable->source().provider()) {
            out->urlLen = copy(executable->sourceURL(), out->url, sizeof(out->url));
            out->line = executable->firstLine();
            out->column = executable->startColumn();
        }
    }
    return 1;
}

extern "C" int32_t rjs_call(void* g, uint64_t fnVal, uint64_t thisVal, const uint64_t* args, uint32_t argc, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue f = JSValue::decode(fnVal);
    auto callData = JSC::getCallData(f);
    if (callData.type == CallData::Type::None)
        return RJS_BAD_ARG;
    if (forbidsExecution(vm, out))
        return RJS_EXCEPTION;
    MarkedArgumentBuffer buf;
    buf.ensureCapacity(argc);
    for (uint32_t i = 0; i < argc; i++)
        buf.append(JSValue::decode(args[i]));
    if (buf.hasOverflowed())
        return RJS_BAD_ARG;
    NakedPtr<Exception> exc;
    JSValue r = JSC::call(go, f, callData, JSValue::decode(thisVal), buf, exc);
    if (exc) {
        if (out)
            *out = JSValue::encode(exc->value());
        return RJS_EXCEPTION;
    }
    if (out)
        *out = JSValue::encode(r);
    return RJS_OK;
}

extern "C" int32_t rjs_construct(void* g, uint64_t ctorVal, const uint64_t* args, uint32_t argc, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue c = JSValue::decode(ctorVal);
    auto constructData = JSC::getConstructData(c);
    if (constructData.type == CallData::Type::None)
        return RJS_BAD_ARG;
    if (forbidsExecution(vm, out))
        return RJS_EXCEPTION;
    MarkedArgumentBuffer buf;
    buf.ensureCapacity(argc);
    for (uint32_t i = 0; i < argc; i++)
        buf.append(JSValue::decode(args[i]));
    if (buf.hasOverflowed())
        return RJS_BAD_ARG;
    JSObject* r = JSC::construct(go, c, constructData, buf);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    *out = JSValue::encode(JSValue(r));
    return RJS_OK;
}

// ---------------------------------------------------------------------------
// Errors / exceptions
// ---------------------------------------------------------------------------

extern "C" void rjs_throw(void* g, uint64_t err)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    auto scope = DECLARE_THROW_SCOPE(vm);
    throwException(go, scope, JSValue::decode(err));
}

extern "C" int32_t rjs_error_create(void* g, uint32_t kind, const char16_t* msg, size_t len, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    WTF::String m = len ? WTF::String(std::span<const char16_t> { msg, len }) : WTF::String();
    JSObject* e;
    switch (kind) {
    case 1: e = createTypeError(go, m); break;
    case 2: e = createRangeError(go, m); break;
    case 3: e = createSyntaxError(go, m); break;
    default: e = createError(go, m); break;
    }
    *out = JSValue::encode(JSValue(e));
    return RJS_OK;
}

extern "C" int32_t rjs_error_info(void* g, uint64_t err, uint64_t* msgOut, uint64_t* stackOut)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue e = JSValue::decode(err);

    JSValue msg = e.isObject() ? e.get(go, vm.propertyNames->message) : e;
    if (takeException(vm, nullptr)) { msg = e; }
    JSString* msgStr = msg.toString(go);
    if (takeException(vm, nullptr)) { msgStr = jsEmptyString(vm); }
    *msgOut = JSValue::encode(JSValue(msgStr));

    JSValue stack = e.isObject() ? e.get(go, vm.propertyNames->stack) : jsUndefined();
    if (takeException(vm, nullptr)) { stack = jsUndefined(); }
    if (stack.isUndefined()) {
        *stackOut = JSValue::encode(jsEmptyString(vm));
    } else {
        JSString* stackStr = stack.toString(go);
        if (takeException(vm, nullptr)) { stackStr = jsEmptyString(vm); }
        *stackOut = JSValue::encode(JSValue(stackStr));
    }
    return RJS_OK;
}

extern "C" int32_t rjs_exception_pending(void* g, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    return takeException(vm, out) ? 1 : 0;
}

// ---------------------------------------------------------------------------
// Typed arrays / ArrayBuffers (introspection; creation goes through the C API)
// ---------------------------------------------------------------------------

struct RjsTaInfo {
    void* data;
    uint32_t length;     // element count
    uint32_t byteLength;
    uint32_t byteOffset;
    uint32_t kind;       // RjsTaKind
    uint32_t detached;
    uint32_t shared;
};

extern "C" int32_t rjs_typedarray_info(void* g, uint64_t v, RjsTaInfo* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    auto* view = dynamicDowncast<JSArrayBufferView>(JSValue::decode(v));
    if (!view)
        return RJS_BAD_ARG;
    out->kind = mapTypedArrayType(typedArrayType(view->type()));
    out->detached = view->isDetached() ? 1 : 0;
    out->shared = view->isShared() ? 1 : 0;
    if (out->detached) {
        out->data = nullptr;
        out->length = 0;
        out->byteLength = 0;
        out->byteOffset = 0;
        return RJS_OK;
    }
    out->data = view->vector();
    out->length = static_cast<uint32_t>(view->length());
    out->byteLength = static_cast<uint32_t>(view->byteLength());
    out->byteOffset = static_cast<uint32_t>(view->byteOffset());
    return RJS_OK;
}

struct RjsAbInfo {
    void* data;
    uint64_t byteLength;
    uint32_t detached;
    uint32_t shared;
};

extern "C" int32_t rjs_arraybuffer_info(void* g, uint64_t v, RjsAbInfo* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    auto* jsBuf = dynamicDowncast<JSArrayBuffer>(JSValue::decode(v));
    if (!jsBuf)
        return RJS_BAD_ARG;
    ArrayBuffer* impl = jsBuf->impl();
    if (!impl) {
        out->data = nullptr;
        out->byteLength = 0;
        out->detached = 1;
        out->shared = 0;
        return RJS_OK;
    }
    out->data = impl->data();
    out->byteLength = impl->byteLength();
    out->detached = out->data ? 0 : 1;
    out->shared = impl->isShared() ? 1 : 0;
    return RJS_OK;
}

extern "C" int32_t rjs_arraybuffer_detach(void* g, uint64_t v)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    auto* jsBuf = dynamicDowncast<JSArrayBuffer>(JSValue::decode(v));
    // A locked buffer (a WebAssembly.Memory's) is not detachable: ECMA-262
    // DetachArrayBuffer throws for it, and the caller says so.
    if (!jsBuf || !jsBuf->impl() || !jsBuf->impl()->isDetachable())
        return RJS_BAD_ARG;
    jsBuf->impl()->detach(vm);
    return RJS_OK;
}

// An ArrayBuffer over host memory that script can neither detach nor move: transfer() copies it and
// a transfer list refuses it, where an unpinned external buffer would hand its bytes to a new one.
// `release(bytes, ctx)` runs once, when rjs_arraybuffer_revoke detaches it or it is collected.
extern "C" int32_t rjs_arraybuffer_lease(void* g, void* bytes, uint64_t length, void (*release)(void*, void*), void* ctx, uint64_t* out)
{
    auto* global = G(g);
    VM& vm = global->vm();
    RjsLock lock(vm);
    if (!bytes || !release)
        return RJS_BAD_ARG;
    // Its collections tell when the heap stops counting a revoked lease.
    observe(vm);
    uint64_t id = vm.identifier().toUInt64();
    auto state = std::make_shared<LeaseState>(LeaseState { id, length, 0 });
    {
        std::lock_guard guard(leaseLock());
        auto& e = leases()[id];
        e.live += length;
        state->bornAt = e.collections;
    }
    auto destructor = createSharedTask<void(void*)>([release, ctx, state](void* data) {
        {
            std::lock_guard guard(leaseLock());
            if (!state->revoked) {
                if (auto found = leaseStates().find(state->buffer); found != leaseStates().end() && found->second == state)
                    leaseStates().erase(found);
                if (auto found = leases().find(state->vm); found != leases().end()) {
                    found->second.live -= std::min(found->second.live, state->length);
                    forgetIfIdle(found);
                }
            }
        }
        release(data, ctx);
    });
    auto buffer = ArrayBuffer::createFromBytes(std::span { static_cast<const uint8_t*>(bytes), static_cast<size_t>(length) }, WTF::move(destructor));
    {
        std::lock_guard guard(leaseLock());
        state->buffer = buffer.ptr();
        leaseStates().emplace(buffer.ptr(), state);
    }
    buffer->pin();
    // Reported as already allocated, so a lease never schedules a collection of the VM's own heap.
    *out = JSValue::encode(JSArrayBuffer::create(vm, global->arrayBufferStructure(ArrayBufferSharingMode::Default), WTF::move(buffer), static_cast<size_t>(length)));
    return RJS_OK;
}

// Pins the ArrayBuffer under `v`, a buffer or a view, and keeps a reference to it until
// rjs_arraybuffer_unhold(`*token`), so that no detach, transfer or lease revoke takes its bytes
// from native code that keeps their address while script may run. `*token` is null for anything
// else, and for a typed array without a buffer yet: its storage is the engine's, never a lease,
// and making a buffer for it would move it.
static void* holdBuffer(ArrayBuffer* buffer)
{
    if (!buffer)
        return nullptr;
    buffer->pin();
    buffer->ref();
    return buffer;
}

extern "C" void rjs_arraybuffer_hold(void* g, uint64_t v, void** token)
{
    *token = nullptr;
    JSValue value = JSValue::decode(v);
    if (!value.isCell())
        return;
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    if (auto* jsBuf = dynamicDowncast<JSArrayBuffer>(value))
        *token = holdBuffer(jsBuf->impl());
    else if (auto* view = dynamicDowncast<JSArrayBufferView>(value); view && view->hasArrayBuffer())
        *token = holdBuffer(view->possiblySharedBuffer());
}

struct RjsHeldBytes {
    void* data; // null when detached
    void* token; // for rjs_arraybuffer_unhold, as rjs_arraybuffer_hold's
    uint64_t byteLength;
    uint64_t length; // elements of a view, bytes of a buffer
    uint64_t byteOffset;
    uint32_t kind; // RjsTaKind of a view, 0 for a buffer
    uint32_t view;
    uint32_t shared;
};

// rjs_arraybuffer_hold and rjs_typedarray_info or rjs_arraybuffer_info in one call.
extern "C" int32_t rjs_bytes_hold(void* g, uint64_t v, RjsHeldBytes* out)
{
    *out = {};
    JSValue value = JSValue::decode(v);
    if (!value.isCell())
        return RJS_BAD_ARG;
    RjsLock lock(G(g)->vm());
    if (auto* view = dynamicDowncast<JSArrayBufferView>(value)) {
        out->view = 1;
        out->kind = mapTypedArrayType(typedArrayType(view->type()));
        out->shared = view->isShared() ? 1 : 0;
        if (view->hasArrayBuffer())
            out->token = holdBuffer(view->possiblySharedBuffer());
        if (!view->isDetached()) {
            out->data = view->vector();
            out->length = view->length();
            out->byteLength = view->byteLength();
            out->byteOffset = view->byteOffset();
        }
        return RJS_OK;
    }
    auto* jsBuf = dynamicDowncast<JSArrayBuffer>(value);
    if (!jsBuf)
        return RJS_BAD_ARG;
    ArrayBuffer* impl = jsBuf->impl();
    out->token = holdBuffer(impl);
    out->shared = impl && impl->isShared() ? 1 : 0;
    if (impl && impl->data()) {
        out->data = impl->data();
        out->byteLength = impl->byteLength();
        out->length = out->byteLength;
    }
    return RJS_OK;
}

extern "C" void rjs_arraybuffer_unhold(void* g, void* token)
{
    if (!token)
        return;
    RjsLock lock(G(g)->vm());
    auto* buffer = static_cast<ArrayBuffer*>(token);
    buffer->unpin();
    buffer->deref();
}

// Ends a lease: every view of it reads as empty from now on, and its release runs. Refused while
// something else still pins it.
extern "C" int32_t rjs_arraybuffer_revoke(void* g, uint64_t v)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    auto* jsBuf = dynamicDowncast<JSArrayBuffer>(JSValue::decode(v));
    ArrayBuffer* impl = jsBuf ? jsBuf->impl() : nullptr;
    if (!impl || impl->isShared() || impl->isWasmMemory())
        return RJS_BAD_ARG;
    if (impl->isDetached())
        return RJS_OK;
    if (impl->isDetachable())
        return RJS_BAD_ARG;
    {
        std::lock_guard guard(leaseLock());
        auto found = leaseStates().find(impl);
        // Not a lease: its pin is someone else's, a hold's included.
        if (found == leaseStates().end())
            return RJS_BAD_ARG;
        impl->unpin();
        if (!impl->isDetachable()) {
            impl->pin();
            return RJS_BAD_ARG;
        }
        auto& state = *found->second;
        auto& e = leases()[state.vm];
        state.revoked = true;
        e.live -= std::min(e.live, state.length);
        (e.collections > state.bornAt ? e.untilFull : e.untilNext) += state.length;
        leaseStates().erase(found);
    }
    // Outside the lock: detaching runs the lease's release, which takes it.
    impl->detach(vm);
    return RJS_OK;
}

// ---------------------------------------------------------------------------
// Promises
// ---------------------------------------------------------------------------

extern "C" uint64_t rjs_promise_pending(void* g)
{
    auto* global = G(g);
    auto& vm = global->vm();
    RjsLock lock(vm);
    return JSValue::encode(JSPromise::create(vm, global->promiseStructure()));
}

extern "C" uint64_t rjs_async_iterator_prototype(void* g)
{
    auto* global = G(g);
    RjsLock lock(global->vm());
    return JSValue::encode(global->asyncIteratorPrototype());
}

extern "C" void rjs_promise_settle(void* g, uint64_t promise, uint64_t value, bool rejected)
{
    auto* global = G(g);
    auto& vm = global->vm();
    RjsLock lock(vm);
    // A VM that is being terminated fails lookups, so the promise may be undefined.
    auto* p = dynamicDowncast<JSPromise>(JSValue::decode(promise));
    if (!p)
        return;
    if (rejected)
        p->reject(vm, JSValue::decode(value));
    else
        p->resolve(global, vm, JSValue::decode(value));
}

extern "C" void rjs_promise_mark_handled(void* g, uint64_t promise)
{
    RjsLock lock(G(g)->vm());
    if (auto* p = dynamicDowncast<JSPromise>(JSValue::decode(promise)))
        p->markAsHandled();
}

extern "C" bool rjs_promise_is_handled(void* g, uint64_t promise)
{
    RjsLock lock(G(g)->vm());
    auto* p = dynamicDowncast<JSPromise>(JSValue::decode(promise));
    return p && p->isHandled();
}

// WebIDL's promise reactions use the realm intrinsics, even when the app patches Promise.prototype.
extern "C" uint64_t rjs_promise_chain(void* g, uint64_t value, uint64_t fulfilled, uint64_t rejected)
{
    auto* global = G(g);
    auto& vm = global->vm();
    RjsLock lock(vm);
    auto* parent = JSPromise::resolvedPromise(global, JSValue::decode(value));
    uint64_t error;
    if (takeException(vm, &error))
        parent = JSPromise::rejectedPromise(global, JSValue::decode(error));
    auto* next = JSPromise::create(vm, global->promiseStructure());
    parent->performPromiseThenExported(vm, global, JSValue::decode(fulfilled), JSValue::decode(rejected), next);
    return JSValue::encode(next);
}

extern "C" int32_t rjs_promise_info(void* g, uint64_t v, uint32_t* statusOut, uint64_t* resultOut)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    auto* p = dynamicDowncast<JSPromise>(JSValue::decode(v));
    if (!p)
        return RJS_BAD_ARG;
    *statusOut = static_cast<uint32_t>(p->status()); // 0 pending, 1 fulfilled, 2 rejected
    *resultOut = JSValue::encode(p->result());
    return RJS_OK;
}

// ---------------------------------------------------------------------------
// Native classes: constructors, accessors, private-name slots
// ---------------------------------------------------------------------------

#include <JavaScriptCore/GetterSetter.h>
#include <JavaScriptCore/PrivateName.h>

// Like rjs_function_create but constructable: `ctorFn` runs for `new F()` /
// Reflect.construct. Inside the construct callback the CallFrame's THIS slot
// holds new.target (JSC convention for C++ constructors).
extern "C" int32_t rjs_function_create_full(void* g, const char16_t* name, size_t nameLen, uint32_t arity, void* callFn, void* ctorFn, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    using RawHostFn = EncodedJSValue(JSC_HOST_CALL_ATTRIBUTES*)(JSGlobalObject*, CallFrame*);
    WTF::String n = nameLen ? WTF::String(std::span<const char16_t> { name, nameLen }) : WTF::String();
    JSFunction* f = JSFunction::create(vm, go, arity, n,
        reinterpret_cast<RawHostFn>(callFn), ImplementationVisibility::Public, NoIntrinsic,
        reinterpret_cast<RawHostFn>(ctorFn));
    *out = JSValue::encode(JSValue(f));
    return RJS_OK;
}

// Defines a spec accessor property. `getter`/`setter` are function values (or
// undefined for write-only/read-only).
extern "C" int32_t rjs_define_accessor(void* g, uint64_t obj, void* atom, uint64_t getter, uint64_t setter, uint32_t attrs)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return RJS_BAD_ARG;
    GetterSetter* gs = GetterSetter::create(vm, go, JSValue::decode(getter), JSValue::decode(setter));
    asObject(base)->putDirectAccessor(go, *static_cast<Identifier*>(atom), gs, mapAttributes(attrs) | PropertyAttribute::Accessor);
    return RJS_OK;
}

// A PRIVATE-name atom: properties keyed by it are invisible to all of JS
// (not even Object.getOwnPropertySymbols) — internal slots for native classes.
extern "C" void* rjs_atom_private(void* g, const char* p, size_t len)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    auto s = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(p), len });
    PrivateName pn(PrivateName::PrivateSymbol, s);
    return new Identifier(Identifier::fromUid(pn));
}

// The well-known Symbol.iterator as an atom, so native classes can implement
// the iteration protocol (for..of, spread, Array.from) without evaluating JS.
extern "C" void* rjs_atom_iterator(void* g)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    return new Identifier(vm.propertyNames->iteratorSymbol);
}

// Enqueues `fn` on the VM's real microtask queue (the HTML `queueMicrotask`).
// InvokeFunctionJob is JSC's "call this function" microtask; the prebuilt
// exports VM::queueMicrotask(QueuedTask&&) (the JSGlobalObject convenience
// overloads aren't in the import lib), and QueuedTask is header-constructible.
extern "C" int32_t rjs_queue_microtask(void* g, uint64_t fn)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue f = JSValue::decode(fn);
    if (!f.isCallable())
        return RJS_BAD_ARG;
    queueRealmOrVM(vm, go, QueuedTask(nullptr, InternalMicrotask::InvokeFunctionJob, 0, go, f));
    return RJS_OK;
}

// Own enumerable string-keyed property names of an object, as a JS array of
// strings (the structured serializer / object walking).
static int32_t enumerableKeys(void* g, uint64_t obj, bool inherited, uint64_t* out, uint32_t max = UINT32_MAX, uint32_t* total = nullptr)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return RJS_BAD_ARG;
    JSObject* o = asObject(base);
    // The Bun fork replaced PropertyNameArray construction with a builder.
    PropertyNameArrayBuilder names(vm, PropertyNameMode::Strings, PrivateSymbolMode::Exclude);
    if (inherited)
        o->getPropertyNames(go, names, DontEnumPropertiesMode::Exclude);
    else
        o->methodTable()->getOwnPropertyNames(o, go, names, DontEnumPropertiesMode::Exclude);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    JSArray* arr = constructEmptyArray(go, nullptr, 0);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    if (total)
        *total = names.size();
    unsigned i = 0;
    for (const auto& id : names) {
        if (i == max)
            break;
        arr->putDirectIndex(go, i++, jsString(vm, id.string()));
    }
    *out = JSValue::encode(JSValue(arr));
    return RJS_OK;
}

extern "C" int32_t rjs_own_keys(void* g, uint64_t obj, uint64_t* out)
{
    return enumerableKeys(g, obj, false, out);
}

// The first `max` of rjs_own_keys and how many there are: no string is made for the others.
extern "C" int32_t rjs_first_own_keys(void* g, uint64_t obj, uint32_t max, uint32_t* total, uint64_t* out)
{
    return enumerableKeys(g, obj, false, out, max, total);
}

extern "C" int32_t rjs_enumerable_keys(void* g, uint64_t obj, uint64_t* out)
{
    return enumerableKeys(g, obj, true, out);
}

// ---------------------------------------------------------------------------
// Structured serialization support (webapi/serialize.rs, webapi/domexception.rs)
//
// HTML's StructuredSerializeInternal branches on INTERNAL SLOTS ([[DateValue]],
// [[RegExpMatcher]], [[MapData]], [[ErrorData]], [[ArrayBufferData]]…), which
// no script can observe without side effects — `instanceof` and
// `Object.prototype.toString` are both forgeable. These read the cell's own
// type instead, so a brand is exactly what the engine says it is.
// ---------------------------------------------------------------------------

#include <JavaScriptCore/BigIntObject.h>
#include <JavaScriptCore/BooleanObject.h>
#include <JavaScriptCore/DateInstance.h>
#include <JavaScriptCore/NumberObject.h>
#include <JavaScriptCore/ProxyObject.h>
#include <JavaScriptCore/RegExpObject.h>
#include <JavaScriptCore/StringObject.h>
#include <JavaScriptCore/SymbolObject.h>
#include <JavaScriptCore/YarrFlags.h>

// Well-known symbols as atoms: 0 iterator, 1 toStringTag, 2 asyncIterator, 3 hasInstance.
extern "C" void* rjs_atom_wellknown(void* g, uint32_t which)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    switch (which) {
    case 0: return new Identifier(vm.propertyNames->iteratorSymbol);
    case 1: return new Identifier(vm.propertyNames->toStringTagSymbol);
    case 2: return new Identifier(vm.propertyNames->asyncIteratorSymbol);
    case 3: return new Identifier(vm.propertyNames->hasInstanceSymbol);
    default: return nullptr;
    }
}

// Stable brand ids (mirrored in glue.rs).
enum RjsBrand : uint32_t {
    RJS_BRAND_NONE = 0,       // not an object
    RJS_BRAND_PLAIN = 1,      // ordinary JSFinalObject
    RJS_BRAND_ARRAY = 2,
    RJS_BRAND_FUNCTION = 3,
    RJS_BRAND_PROXY = 4,
    RJS_BRAND_DATE = 5,
    RJS_BRAND_REGEXP = 6,
    RJS_BRAND_MAP = 7,
    RJS_BRAND_SET = 8,
    RJS_BRAND_ERROR = 9,
    RJS_BRAND_BOOLEAN_OBJECT = 10,
    RJS_BRAND_NUMBER_OBJECT = 11,
    RJS_BRAND_STRING_OBJECT = 12,
    RJS_BRAND_BIGINT_OBJECT = 13,
    RJS_BRAND_SYMBOL_OBJECT = 14,
    RJS_BRAND_ARRAY_BUFFER = 15,
    RJS_BRAND_SHARED_ARRAY_BUFFER = 16,
    RJS_BRAND_VIEW = 17,      // typed array or DataView (taKind says which)
    RJS_BRAND_PROMISE = 18,
    RJS_BRAND_GLOBAL = 19,
    RJS_BRAND_OTHER = 20,     // any other object with internal slots (WeakMap, generator, arguments, C-API object…)
};

enum : uint32_t {
    RJS_BF_DETACHED = 1,
    RJS_BF_RESIZABLE = 2,        // AB: resizable/growable; view: backed by one
    RJS_BF_LENGTH_TRACKING = 4,  // view: length follows its buffer
    RJS_BF_REDJS_SLOT = 8,       // carries a "redjs#…" private-name slot (a redjs platform object)
    RJS_BF_NOT_DETACHABLE = 16,  // AB: cannot be detached
    RJS_BF_MOVABLE = 32,         // AB: rjs_arraybuffer_take moves its contents
};

namespace {

// An explicit instantiation may name a private member.
template<typename Tag, typename Tag::type Member>
struct MemberOf {
    friend typename Tag::type memberPointer(Tag) { return Member; }
};
struct ContentsOfBuffer {
    using type = ArrayBufferContents ArrayBuffer::*;
    friend type memberPointer(ContentsOfBuffer);
};
struct DestructorOfContents {
    using type = ArrayBufferDestructorFunction ArrayBufferContents::*;
    friend type memberPointer(DestructorOfContents);
};
template struct MemberOf<ContentsOfBuffer, &ArrayBuffer::m_contents>;
template struct MemberOf<DestructorOfContents, &ArrayBufferContents::m_destructor>;

// Contents the engine allocated and frees itself. Others (host memory a deallocator or nobody frees,
// a resizable buffer's reservation, a WebAssembly memory) never leave their VM without a copy.
bool hasMovableContents(ArrayBuffer& buffer)
{
    if (buffer.isShared() || !buffer.isDetachable() || buffer.isDetached() || buffer.isWasmMemory()
        || buffer.isResizableOrGrowableShared())
        return false;
    auto& destructor = (buffer.*memberPointer(ContentsOfBuffer {})).*memberPointer(DestructorOfContents {});
    return destructor && destructor.get() == ArrayBuffer::primitiveGigacageDestructor().ptr();
}

} // namespace

struct RjsBrandInfo {
    uint32_t brand;
    uint32_t flags;
    uint32_t taKind;
    uint32_t reserved;
    uint64_t byteLength;    // ArrayBuffer
    uint64_t byteOffset;    // view: [[ByteOffset]]
    uint64_t length;        // view: [[ArrayLength]] (DataView: [[ByteLength]])
    uint64_t maxByteLength; // resizable ArrayBuffer
    double number;          // Date: [[DateValue]]
    void* data;             // ArrayBuffer bytes (copy before any allocation)
};

namespace {

// A redjs native class keeps its internal slots under private names minted by
// rjs_atom_private as "redjs#…". Class private fields (`#x`) are private names
// too, but their description never starts with "redjs#", and an ordinary
// object that only has those is still an ordinary object to HTML.
bool hasRedjsSlot(JSGlobalObject* go, JSObject* o)
{
    VM& vm = go->vm();
    PropertyNameArrayBuilder names(vm, PropertyNameMode::Symbols, PrivateSymbolMode::Include);
    o->methodTable()->getOwnPropertyNames(o, go, names, DontEnumPropertiesMode::Include);
    if (takeException(vm, nullptr))
        return false;
    for (const auto& id : names) {
        auto* uid = id.impl();
        if (!uid || !uid->isSymbol() || !static_cast<SymbolImpl*>(uid)->isPrivate())
            continue;
        if (WTF::String(uid).startsWith("redjs#"_s))
            return true;
    }
    return false;
}

} // namespace

// What a Proxy wraps, no trap run; undefined for a revoked one and for anything else.
extern "C" uint64_t rjs_proxy_target(void* g, uint64_t v)
{
    RjsLock lock(G(g)->vm());
    auto* proxy = dynamicDowncast<ProxyObject>(JSValue::decode(v));
    return JSValue::encode(proxy && !proxy->isRevoked() ? JSValue(proxy->target()) : jsUndefined());
}

extern "C" uint32_t rjs_brand(void* g, uint64_t v, RjsBrandInfo* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    *out = RjsBrandInfo {};
    JSValue val = JSValue::decode(v);
    if (!v || !val.isObject())
        return out->brand = RJS_BRAND_NONE;
    JSObject* o = asObject(val);
    uint32_t b = RJS_BRAND_OTHER;
    switch (o->type()) {
    case ProxyObjectType: b = RJS_BRAND_PROXY; break;
    case GlobalObjectType:
    case GlobalProxyType: b = RJS_BRAND_GLOBAL; break;
    case ArrayType:
    case DerivedArrayType: b = RJS_BRAND_ARRAY; break;
    case JSDateType:
        b = RJS_BRAND_DATE;
        out->number = downcast<DateInstance>(o)->internalNumber();
        break;
    case RegExpObjectType: b = RJS_BRAND_REGEXP; break;
    case JSMapType: b = RJS_BRAND_MAP; break;
    case JSSetType: b = RJS_BRAND_SET; break;
    case ErrorInstanceType: b = RJS_BRAND_ERROR; break;
    case BooleanObjectType: b = RJS_BRAND_BOOLEAN_OBJECT; break;
    case NumberObjectType: b = RJS_BRAND_NUMBER_OBJECT; break;
    case StringObjectType:
    case DerivedStringObjectType: b = RJS_BRAND_STRING_OBJECT; break;
    case JSPromiseType: b = RJS_BRAND_PROMISE; break;
    case ArrayBufferType: {
        ArrayBuffer* impl = downcast<JSArrayBuffer>(o)->impl();
        b = (impl && impl->isShared()) ? RJS_BRAND_SHARED_ARRAY_BUFFER : RJS_BRAND_ARRAY_BUFFER;
        if (!impl || impl->isDetached()) {
            out->flags |= RJS_BF_DETACHED;
            break;
        }
        out->data = impl->data();
        out->byteLength = impl->byteLength();
        if (impl->isResizableOrGrowableShared()) {
            out->flags |= RJS_BF_RESIZABLE;
            out->maxByteLength = impl->maxByteLength().value_or(impl->byteLength());
        }
        if (!impl->isDetachable())
            out->flags |= RJS_BF_NOT_DETACHABLE;
        if (hasMovableContents(*impl))
            out->flags |= RJS_BF_MOVABLE;
        break;
    }
    case Int8ArrayType:
    case Uint8ArrayType:
    case Uint8ClampedArrayType:
    case Int16ArrayType:
    case Uint16ArrayType:
    case Int32ArrayType:
    case Uint32ArrayType:
    case Float16ArrayType:
    case Float32ArrayType:
    case Float64ArrayType:
    case BigInt64ArrayType:
    case BigUint64ArrayType:
    case DataViewType: {
        auto* view = downcast<JSArrayBufferView>(o);
        b = RJS_BRAND_VIEW;
        out->taKind = mapTypedArrayType(typedArrayType(view->type()));
        if (view->isDetached())
            out->flags |= RJS_BF_DETACHED;
        if (view->isResizableOrGrowableShared())
            out->flags |= RJS_BF_RESIZABLE;
        if (view->isAutoLength())
            out->flags |= RJS_BF_LENGTH_TRACKING;
        out->byteOffset = view->byteOffsetRaw();
        out->length = view->lengthRaw();
        break;
    }
    default:
        if (dynamicDowncast<BigIntObject>(o))
            b = RJS_BRAND_BIGINT_OBJECT;
        else if (dynamicDowncast<SymbolObject>(o))
            b = RJS_BRAND_SYMBOL_OBJECT;
        else if (o->isCallable())
            b = RJS_BRAND_FUNCTION;
        else if (o->type() == FinalObjectType || o->type() == CompiledObjectType)
            b = RJS_BRAND_PLAIN;
        break;
    }
    if ((b == RJS_BRAND_PLAIN || b == RJS_BRAND_ERROR) && hasRedjsSlot(go, o))
        out->flags |= RJS_BF_REDJS_SLOT;
    out->brand = b;
    return b;
}

// The primitive inside a Boolean/Number/String/BigInt/Symbol wrapper object.
extern "C" int32_t rjs_wrapper_value(void* g, uint64_t v, uint64_t* out)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    JSValue w = JSValue::decode(v);
    JSWrapperObject* wo = nullptr;
    if (auto* x = dynamicDowncast<BooleanObject>(w))
        wo = x;
    else if (auto* x = dynamicDowncast<NumberObject>(w))
        wo = x;
    else if (auto* x = dynamicDowncast<StringObject>(w))
        wo = x;
    else if (auto* x = dynamicDowncast<BigIntObject>(w))
        wo = x;
    else if (auto* x = dynamicDowncast<SymbolObject>(w))
        wo = x;
    if (!wo)
        return RJS_BAD_ARG;
    *out = JSValue::encode(wo->internalValue());
    return RJS_OK;
}

// [[OriginalSource]] and [[OriginalFlags]] of a RegExp, as JS strings.
extern "C" int32_t rjs_regexp_parts(void* g, uint64_t v, uint64_t* pattern, uint64_t* flags)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    auto* r = dynamicDowncast<RegExpObject>(JSValue::decode(v));
    if (!r)
        return RJS_BAD_ARG;
    RegExp* re = r->regExp();
    *pattern = JSValue::encode(jsString(vm, re->pattern()));
    auto fs = Yarr::flagsString(re->flags());
    *flags = JSValue::encode(jsString(vm, WTF::String(fs.span())));
    return RJS_OK;
}

// [[Get]] with a VALUE key (ToPropertyKey) — getters run, exceptions come back.
extern "C" int32_t rjs_get_v(void* g, uint64_t obj, uint64_t key, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    Identifier pk = JSValue::decode(key).toPropertyKey(go);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    JSValue r = JSValue::decode(obj).get(go, pk);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    *out = JSValue::encode(r);
    return RJS_OK;
}

// HasOwnProperty with a VALUE key: 1 / 0, -1 exception (in *exc), -2 not an object.
extern "C" int32_t rjs_has_own_v(void* g, uint64_t obj, uint64_t key, uint64_t* exc)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return -2;
    Identifier pk = JSValue::decode(key).toPropertyKey(go);
    if (takeException(vm, exc))
        return -1;
    bool r = asObject(base)->hasOwnProperty(go, pk);
    if (takeException(vm, exc))
        return -1;
    return r ? 1 : 0;
}

// CreateDataProperty with a VALUE key (index keys land as indices).
extern "C" int32_t rjs_define_v(void* g, uint64_t obj, uint64_t key, uint64_t val)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return RJS_BAD_ARG;
    Identifier pk = JSValue::decode(key).toPropertyKey(go);
    if (takeException(vm, nullptr))
        return RJS_EXCEPTION;
    asObject(base)->putDirectMayBeIndex(go, pk, JSValue::decode(val));
    if (takeException(vm, nullptr))
        return RJS_EXCEPTION;
    return RJS_OK;
}

// Internal slots ignore Proxy traps and the prototype chain.
extern "C" uint64_t rjs_private_slot(void* g, uint64_t obj, void* atom)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    JSValue value = base.isObject() ? asObject(base)->getDirect(vm, *static_cast<Identifier*>(atom)) : JSValue();
    return JSValue::encode(value ? value : jsUndefined());
}

// An OWN DATA property: 1 (+ value), 0 absent or an accessor, -1 exception.
// HTML's Error serialization reads `message` this way ("if IsDataDescriptor").
extern "C" int32_t rjs_get_own_data(void* g, uint64_t obj, void* atom, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return 0;
    JSObject* o = asObject(base);
    const Identifier& id = *static_cast<Identifier*>(atom);
    PropertySlot slot(o, PropertySlot::InternalMethodType::GetOwnProperty);
    bool has = o->methodTable()->getOwnPropertySlot(o, go, id, slot);
    if (takeException(vm, out))
        return -1;
    if (!has || slot.isAccessor())
        return 0;
    JSValue r = slot.getValue(go, id);
    if (takeException(vm, out))
        return -1;
    *out = JSValue::encode(r);
    return 1;
}

// A JS string from Latin-1 bytes (not UTF-8: every byte is one code unit).
extern "C" int32_t rjs_string_latin1(void* g, const uint8_t* p, size_t len, uint64_t* out)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    if (!len) {
        *out = JSValue::encode(jsEmptyString(vm));
        return RJS_OK;
    }
    *out = JSValue::encode(jsString(vm, WTF::String(std::span<const Latin1Character> { reinterpret_cast<const Latin1Character*>(p), len })));
    return RJS_OK;
}

// A view's [[ViewedArrayBuffer]] (materialised for a fast typed array — the
// serializer needs the buffer's identity, two views on one buffer stay one).
extern "C" int32_t rjs_view_buffer(void* g, uint64_t v, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    auto* view = dynamicDowncast<JSArrayBufferView>(JSValue::decode(v));
    if (!view)
        return RJS_BAD_ARG;
    JSArrayBuffer* b = view->possiblySharedJSBuffer(go);
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    if (!b)
        return RJS_BAD_ARG;
    *out = JSValue::encode(JSValue(b));
    return RJS_OK;
}

// 1 (+ length) when `v` is a JSArray whose own enumerable properties are
// exactly its indices 0..length-1 — no holes, no accessors, no extra named
// properties — so it can go over the wire as a bare value list.
extern "C" int32_t rjs_array_dense(void* g, uint64_t v, uint32_t* lenOut)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue val = JSValue::decode(v);
    if (!isJSArray(val))
        return 0;
    JSArray* a = downcast<JSArray>(val);
    uint32_t len = a->length();
    for (uint32_t i = 0; i < len; i++) {
        if (!a->canGetIndexQuickly(i))
            return 0;
    }
    PropertyNameArrayBuilder names(vm, PropertyNameMode::Strings, PrivateSymbolMode::Exclude);
    a->getOwnNonIndexPropertyNames(go, names, DontEnumPropertiesMode::Exclude);
    if (takeException(vm, nullptr))
        return 0;
    for (const auto& id : names) {
        (void)id;
        return 0;
    }
    *lenOut = len;
    return 1;
}

// HTML's property step — "if ! HasOwnProperty(value, key) is true, then let
// inputValue be ? value.[[Get]](key, value)" — as ONE own lookup. Only for an
// ordinary object or an Array (proxies never get here), where the two are the
// same thing: 1 present (*out = the value; a getter has run), 0 absent,
// -1 exception (in *out).
extern "C" int32_t rjs_own_get_v(void* g, uint64_t obj, uint64_t key, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return 0;
    JSObject* o = asObject(base);
    Identifier pk = JSValue::decode(key).toPropertyKey(go);
    if (takeException(vm, out))
        return -1;
    PropertySlot slot(o, PropertySlot::InternalMethodType::Get);
    bool has = o->methodTable()->getOwnPropertySlot(o, go, pk, slot);
    if (takeException(vm, out))
        return -1;
    if (!has)
        return 0;
    JSValue r = slot.getValue(go, pk);
    if (takeException(vm, out))
        return -1;
    *out = JSValue::encode(r);
    return 1;
}

// rjs_own_get_v for an array-index key, without making a string of it; an
// Array's plain element is read straight out of its butterfly.
extern "C" int32_t rjs_own_get_index(void* g, uint64_t obj, uint32_t index, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return 0;
    JSObject* o = asObject(base);
    if (auto* a = dynamicDowncast<JSArray>(o)) {
        if (a->canGetIndexQuickly(index)) {
            *out = JSValue::encode(a->getIndexQuickly(index));
            return 1;
        }
    }
    PropertySlot slot(o, PropertySlot::InternalMethodType::Get);
    bool has = o->methodTable()->getOwnPropertySlotByIndex(o, go, index, slot);
    if (takeException(vm, out))
        return -1;
    if (!has)
        return 0;
    JSValue r = slot.getValue(go, static_cast<uint64_t>(index));
    if (takeException(vm, out))
        return -1;
    *out = JSValue::encode(r);
    return 1;
}

// CreateDataProperty(obj, index, val) — never a setter on the prototype chain.
extern "C" int32_t rjs_define_index(void* g, uint64_t obj, uint32_t index, uint64_t val)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return RJS_BAD_ARG;
    asObject(base)->putDirectIndex(go, index, JSValue::decode(val));
    if (takeException(vm, nullptr))
        return RJS_EXCEPTION;
    return RJS_OK;
}

// The VM's soft stack limit on this thread (0 when it has none yet). The
// serializer recurses natively and stops where JS would: a graph too deep to
// walk is a RangeError, as in a browser, never a native stack overflow.
extern "C" uintptr_t rjs_stack_soft_limit(void* g)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    return reinterpret_cast<uintptr_t>(vm.softStackLimit());
}

// ---------------------------------------------------------------------------
// Memory release (level transitions / background): full GC + return free
// malloc pages to the OS (bmalloc scavenge).
// ---------------------------------------------------------------------------

#include <wtf/FastMalloc.h>

// ---------------------------------------------------------------------------
// JSC's own timers.
//
// The incremental sweeper, the eden/full GC activity callbacks and the
// stop-if-necessary timer are JSRunLoopTimers: RunLoop timers on the thread
// that created the VM. This prebuilt's RunLoop (USE_BUN_EVENT_LOOP, with
// Bun's hooks left at their defaults) is the GENERIC one, whose timers fire
// only when something runs that RunLoop — and nothing did. So no timer-driven
// collection ever ran: the heap grew by allocation-triggered eden collections,
// was never swept in the background, and never shrank. The Argon client sat
// at a 280 MB GC heap capacity for 85 MB of live objects after two idle
// minutes; one full collection took it to 110 MB and 175 MB of RAM went back
// (skathi research/reports/m26/perf-mem-2.md).
//
// One non-blocking turn (RunMode::Iterate: the due timers and the dispatched
// functions, then return) from the pump, between waves, is how a host that
// owns the loop services them; the timers then decide WHEN to collect and
// sweep, exactly as in Safari or Bun.
// ---------------------------------------------------------------------------

#include <wtf/RunLoop.h>

extern "C" void rjs_run_loop_cycle()
{
#if REDJS_DEBUGGER
    if (rjsDebuggerHoldsThread())
        return;
    rjsDebuggerKeepAwaitSteps();
#endif
    WTF::RunLoop::cycle();
}

#include <JavaScriptCore/GCActivityCallback.h>
#include <JavaScriptCore/IncrementalSweeper.h>

// Seconds until the first of `g`'s GC timers fires, -1 when none is armed: an
// embedder that stops pumping while idle must still pump for them.
extern "C" double rjs_gc_timers_due_s(void* g)
{
    Heap& heap = G(g)->vm().heap;
    JSRunLoopTimer* timers[] = { heap.fullActivityCallback(), heap.edenActivityCallback(), &heap.sweeper() };
    double due = -1;
    for (JSRunLoopTimer* timer : timers) {
        if (!timer)
            continue;
        if (auto left = timer->timeUntilFire(); left && (due < 0 || left->seconds() < due))
            due = std::max(left->seconds(), 0.0);
    }
    return due;
}

// Starts a full collection off this thread once the heap has doubled since the last one, and by
// `floor` bytes at least. The storage a Map or Set replaced points at the one after it: once one of
// them is old, young collections keep everything the table held since. JSC lets a small heap grow to
// 32 MB before it collects that, and its timer waits longer the less the last full collection freed.
extern "C" void rjs_collect_grown(void* g, uint64_t floor)
{
    VM& vm = G(g)->vm();
    size_t full = vm.heap.sizeAfterLastFullCollection();
    if (vm.heap.sizeAfterLastCollection() < full + std::max<size_t>(full, floor))
        return;
    RjsLock lock(vm);
    vm.heap.collectAsync(CollectionScope::Full);
}

// rjs_release_memory, after throwing away all compiled code (bytecode, JIT)
// that is not running — what JSC's VM::shrinkFootprintWhenIdle does. Every
// function compiles again from its source the next time it is called. A
// measuring tool: what is left after it is the program's DATA, and the
// difference is what its CODE held.
extern "C" void rjs_release_memory_and_code(void* g)
{
    VM& vm = G(g)->vm();
    {
        RjsLock lock(vm);
        vm.deleteAllCode(DeleteAllCodeIfNotCollecting);
        vm.heap.collectNow(Sync, CollectionScope::Full);
        vm.heap.collectNow(Sync, CollectionScope::Full);
    }
    WTF::releaseFastMallocFreeMemory();
}

extern "C" void rjs_release_memory(void* g)
{
    VM& vm = G(g)->vm();
    {
        RjsLock lock(vm);
        vm.heap.collectNow(Sync, CollectionScope::Full);
        vm.heap.collectNow(Sync, CollectionScope::Full); // finalize weaks/finalizers freed by pass 1
    }
    WTF::releaseFastMallocFreeMemory();
}

// ---------------------------------------------------------------------------
// Agents: a context that owns its thread (a worker), stopped from another
// thread and destroyed on its own.
// ---------------------------------------------------------------------------

#include <JavaScriptCore/Protect.h>
#include <JavaScriptCore/TopExceptionScope.h>

namespace {
struct DeferredLock {
    using type = WTF::Lock DeferredWorkTimer::*;
    friend type memberPointer(DeferredLock);
};
struct DeferredTasks {
    using type = Deque<std::tuple<Ref<DeferredWorkTimer::Ticket>, DeferredWorkTimer::Task>> DeferredWorkTimer::*;
    friend type memberPointer(DeferredTasks);
};
template struct MemberOf<DeferredLock, &DeferredWorkTimer::m_taskLock>;
template struct MemberOf<DeferredTasks, &DeferredWorkTimer::m_tasks>;
}

extern "C" void rjs_agent_waker(void* g, void* data, void (*wake)(void*), void (*release)(void*))
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    auto* timer = vm.deferredWorkTimer.ptr();
    std::unique_ptr<void, decltype(release)> state(data, release);
    if (timer->onScheduleWorkSoon)
        return;
    // The hook replaces JSC's enqueue. Keep its queue so doWork owns cancellation,
    // ticket removal and microtask checkpoints. The agent waits outside JSC's run loop.
    timer->onScheduleWorkSoon = [timer, state = WTF::move(state), wake](Ref<DeferredWorkTimer::Ticket>&& ticket, DeferredWorkTimer::Task&& task) {
        {
            std::lock_guard guard(timer->*memberPointer(DeferredLock {}));
            (timer->*memberPointer(DeferredTasks {})).append(std::make_tuple(WTF::move(ticket), WTF::move(task)));
        }
        wake(state.get());
    };
}

// On the agent's thread, before it runs script. Returns its VM for
// rjs_agent_request_termination. A trap raised from another thread can only
// throw an exception that already exists, and a terminated worker never runs
// script again.
extern "C" void* rjs_agent_prepare(void* g)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    vm.ensureTerminationException();
    vm.forbidExecutionOnTermination();
    return &vm;
}

// Any thread. `vm` must stay alive for the call: the caller holds the lock
// that rjs_agent_destroy's caller takes before the VM goes.
extern "C" void rjs_agent_request_termination(void* vm)
{
    static_cast<VM*>(vm)->notifyNeedTermination();
#if REDJS_DEBUGGER
    rjsDebuggerInterrupt(*static_cast<VM*>(vm));
#endif
}

// C API calls can clear a termination exception while a native callback is on the stack.
extern "C" void rjs_check_termination(void* g)
{
    VM& vm = G(g)->vm();
    if (vm.hasPendingTermination() && vm.isEntered()) [[unlikely]]
        vm.throwTerminationExceptionIfNeeded();
#if REDJS_DEBUGGER
    rjsDebuggerStopAgain(vm);
#endif
}

// 1 once termination was requested or has run. The agent's thread.
extern "C" int32_t rjs_agent_terminating(void* g)
{
    VM& vm = G(g)->vm();
    return vm.executionForbidden() || vm.hasPendingTermination() ? 1 : 0;
}

// 1 if `v` is the exception a termination throws, which is never an error.
// No lock: a VM that was terminated already has that exception, and taking the
// lock would drain microtasks when it is released.
extern "C" int32_t rjs_is_termination(void* g, uint64_t v)
{
    VM& vm = G(g)->vm();
    if (!vm.executionForbidden() && !vm.hasPendingTermination())
        return 0;
    return JSValue::decode(v) == JSValue(vm.ensureTerminationException()->value()) ? 1 : 0;
}

// No script of `g`'s VM runs after this, queued microtasks included. 2 when
// JS of it is on the stack.
extern "C" int32_t rjs_agent_forbid_execution(void* g)
{
    VM& vm = G(g)->vm();
    if (vm.isEntered())
        return RJS_BAD_ARG;
    RjsLock lock(vm);
    vm.defaultMicrotaskQueue().clear();
    vm.ensureTerminationException();
    vm.setExecutionForbidden();
    return RJS_OK;
}

namespace {
void dropFieldAtoms(VM&);
}

extern "C" void rjs_release_field_atoms(void* g)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    dropFieldAtoms(vm);
}

// Destroys the context's VM, on the thread that created it, with nothing of
// it on the stack. Every context of the VM goes; any
// reference to them after this is a use after free. 2 when JS is running.
extern "C" int32_t rjs_agent_destroy(void* g)
{
    JSGlobalObject* global = G(g);
    VM& vm = global->vm();
    if (vm.isEntered())
        return RJS_BAD_ARG;
#if REDJS_DEBUGGER
    rjsDebuggerForgetVM(vm);
#endif
    RjsGcObserver* observer = nullptr;
    {
        std::lock_guard guard(gcObserversLock());
        auto& observers = gcObservers();
        if (auto found = observers.find(vm.identifier().toUInt64()); found != observers.end()) {
            observer = found->second;
            observers.erase(found);
        }
    }
    {
        std::lock_guard guard(leaseLock());
        leases().erase(vm.identifier().toUInt64());
    }
    {
        // ~VM runs inside ~JSLockHolder, before the unlock, as ~VM requires.
        JSLockHolder holder(vm);
        if (observer)
            vm.heap.removeObserver(observer);
        vm.clearHasTerminationRequest();
        {
            auto scope = DECLARE_TOP_EXCEPTION_SCOPE(vm);
            scope.clearException();
        }
        vm.defaultMicrotaskQueue().clear();
        dropFieldAtoms(vm);
        vm.deleteAllCode(PreventCollectionAndDeleteAllCode);
        gcUnprotect(global);
        global = nullptr;
        vm.heap.collectNow(Sync, CollectionScope::Full);
        // The context's own reference, and any the C API handed out for it.
        while (vm.refCount() > 1)
            vm.derefSuppressingSaferCPPChecking();
    }
    delete observer;
    return RJS_OK;
}

// An ArrayBuffer's contents outside any VM: taken from one (which detaches
// it, without a copy) and adopted by another, on any thread. Only contents
// the engine allocated itself move (RJS_BF_MOVABLE); null for the rest.
extern "C" void* rjs_arraybuffer_take(void* g, uint64_t v, void** data, uint64_t* length)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    auto* jsBuf = dynamicDowncast<JSArrayBuffer>(JSValue::decode(v));
    ArrayBuffer* impl = jsBuf ? jsBuf->impl() : nullptr;
    if (!impl || !hasMovableContents(*impl))
        return nullptr;
    auto contents = std::make_unique<ArrayBufferContents>();
    if (!impl->transferTo(vm, *contents) || !contents->data())
        return nullptr;
    *data = contents->data();
    *length = contents->sizeInBytes();
    return contents.release();
}

// Consumes `contents`, which no longer exists after the call either way.
extern "C" int32_t rjs_arraybuffer_adopt(void* g, void* contents, uint64_t* out)
{
    std::unique_ptr<ArrayBufferContents> owned(static_cast<ArrayBufferContents*>(contents));
    auto* global = G(g);
    VM& vm = global->vm();
    RjsLock lock(vm);
    if (!owned)
        return RJS_BAD_ARG;
    auto* buffer = JSArrayBuffer::create(vm, global->arrayBufferStructure(ArrayBufferSharingMode::Default), ArrayBuffer::create(WTF::move(*owned)));
    *out = JSValue::encode(buffer);
    return RJS_OK;
}

extern "C" void rjs_arraybuffer_contents_free(void* contents)
{
    delete static_cast<ArrayBufferContents*>(contents);
}

// ---------------------------------------------------------------------------
// JSON-shaped values, for embedders that exchange values with the meaning a
// JSON round trip gives them (JSON.stringify on the way in, JSON.parse on the
// way out) without the text: one value as JSON.stringify sees it, an object's
// fields by atom, and a whole value built from a flat encoding.
// ---------------------------------------------------------------------------

#include <JavaScriptCore/ArrayConstructor.h>
#include <JavaScriptCore/JSONObject.h>
#include <JavaScriptCore/ProxyObject.h>
#include <wtf/text/ASCIIFastPath.h>
#include <unordered_map>

enum RjsJsonKind : uint32_t {
    RJS_JSON_ABSENT = 0,
    RJS_JSON_NULL = 1,
    RJS_JSON_FALSE = 2,
    RJS_JSON_TRUE = 3,
    RJS_JSON_NUMBER = 4,
    RJS_JSON_STRING8 = 5,
    RJS_JSON_STRING16 = 6,
    RJS_JSON_ARRAY = 7,
    RJS_JSON_OBJECT = 8,
    RJS_JSON_PROXY = 9,
    RJS_JSON_BIGINT = 10,
    RJS_JSON_UNREAD = 11,
};

struct RjsJsonNode {
    uint64_t value;
    double number;
    const void* ptr;
    uint32_t len;
    uint32_t kind;
};

namespace {

void jsonString(JSGlobalObject* go, JSString* s, RjsJsonNode* out)
{
    out->value = JSValue::encode(s);
    out->kind = RJS_JSON_STRING8;
    auto held = s->value(go);
    const WTF::String& w = held;
    auto* impl = w.impl();
    if (!impl || !impl->length())
        return;
    out->len = impl->length();
    if (impl->is8Bit())
        out->ptr = impl->span8().data();
    else {
        out->kind = RJS_JSON_STRING16;
        out->ptr = impl->span16().data();
    }
}

void jsonNumber(double d, RjsJsonNode* out)
{
    if (std::isfinite(d)) {
        out->kind = RJS_JSON_NUMBER;
        out->number = d;
    } else
        out->kind = RJS_JSON_NULL;
}

// SerializeJSONProperty after toJSON: what the value is written as.
int32_t jsonClassify(JSGlobalObject* go, VM& vm, JSValue val, RjsJsonNode* out)
{
    out->value = JSValue::encode(val);
    if (!val || val.isUndefined() || val.isSymbol())
        return out->kind = RJS_JSON_ABSENT, RJS_OK;
    if (val.isNull())
        return out->kind = RJS_JSON_NULL, RJS_OK;
    if (val.isBoolean())
        return out->kind = val.asBoolean() ? RJS_JSON_TRUE : RJS_JSON_FALSE, RJS_OK;
    if (val.isNumber())
        return jsonNumber(val.asNumber(), out), RJS_OK;
    if (val.isString()) {
        jsonString(go, asString(val), out);
        return takeException(vm, &out->value) ? RJS_EXCEPTION : RJS_OK;
    }
    if (val.isBigInt())
        return out->kind = RJS_JSON_BIGINT, RJS_OK;
    if (!val.isObject())
        return out->kind = RJS_JSON_OBJECT, RJS_OK;
    JSObject* o = asObject(val);
    if (o->isCallable())
        return out->kind = RJS_JSON_ABSENT, RJS_OK;
    switch (o->type()) {
    case NumberObjectType: {
        double d = val.toNumber(go);
        if (takeException(vm, &out->value))
            return RJS_EXCEPTION;
        return jsonNumber(d, out), RJS_OK;
    }
    case StringObjectType:
    case DerivedStringObjectType: {
        JSString* s = val.toString(go);
        if (takeException(vm, &out->value))
            return RJS_EXCEPTION;
        jsonString(go, s, out);
        return takeException(vm, &out->value) ? RJS_EXCEPTION : RJS_OK;
    }
    case BooleanObjectType:
        return out->kind = uncheckedDowncast<BooleanObject>(o)->internalValue().asBoolean() ? RJS_JSON_TRUE : RJS_JSON_FALSE, RJS_OK;
    case ProxyObjectType: {
        bool array = isArray(go, val);
        if (takeException(vm, &out->value))
            return RJS_EXCEPTION;
        return out->kind = array ? RJS_JSON_ARRAY : RJS_JSON_PROXY, RJS_OK;
    }
    default:
        break;
    }
    if (auto* big = dynamicDowncast<BigIntObject>(o)) {
        out->value = JSValue::encode(big->internalValue());
        return out->kind = RJS_JSON_BIGINT, RJS_OK;
    }
    out->kind = isJSArray(val) ? RJS_JSON_ARRAY : RJS_JSON_OBJECT;
    return RJS_OK;
}

// `val.toJSON(key)` in place of `val` when it has one; `key()` makes the key.
template<typename Key>
int32_t jsonToJSON(JSGlobalObject* go, VM& vm, JSValue& val, void* toJSON, const Key& key, RjsJsonNode* out)
{
    JSValue fn = val.get(go, *static_cast<Identifier*>(toJSON));
    if (takeException(vm, &out->value))
        return RJS_EXCEPTION;
    if (!fn.isCallable())
        return RJS_OK;
    auto callData = JSC::getCallData(fn);
    MarkedArgumentBuffer args;
    args.append(key());
    NakedPtr<Exception> exc;
    val = JSC::call(go, fn, callData, val, args, exc);
    if (exc) {
        out->value = JSValue::encode(exc->value());
        return RJS_EXCEPTION;
    }
    return RJS_OK;
}

} // namespace

// `v` as JSON.stringify writes it: toJSON called with `key` (a string value),
// else `keyAtom`'s name, else the string of `index`; then unboxed and classified.
extern "C" int32_t rjs_json_node(void* g, uint64_t v, void* toJSON, uint64_t key, void* keyAtom, uint32_t index, RjsJsonNode* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    *out = RjsJsonNode {};
    JSValue val = JSValue::decode(v);
    if (val.isObject() || val.isBigInt()) {
        int32_t r = jsonToJSON(go, vm, val, toJSON, [&]() -> JSValue {
            if (key)
                return JSValue::decode(key);
            if (keyAtom)
                return jsString(vm, static_cast<Identifier*>(keyAtom)->string());
            return jsString(vm, String::number(index));
        }, out);
        if (r != RJS_OK)
            return r;
    }
    return jsonClassify(go, vm, val, out);
}

// Elements `start`.. of an array whose length was `len`, each as rjs_json_node
// makes it with its index. Stops at `len`, after `cap` elements, or after the
// first element that may have run JS (an object or a BigInt, or any element of
// an array that is not plain), so nothing is read ahead of what JS could change.
// `count` is how many were read; on an exception, out[0].value is what was thrown.
extern "C" int32_t rjs_json_items(void* g, uint64_t array, uint32_t start, uint32_t len, void* toJSON, RjsJsonNode* out, uint32_t cap, uint32_t* count)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    *count = 0;
    JSValue base = JSValue::decode(array);
    if (!base.isObject() || !cap)
        return RJS_BAD_ARG;
    JSObject* a = asObject(base);
    bool plain = isJSArray(a) && go->isOriginalArrayStructure(a->structure()) && go->arrayPrototypeChainIsSane();
    for (uint32_t i = start; i < len && *count < cap; ++i) {
        RjsJsonNode* node = &out[*count];
        *node = RjsJsonNode {};
        JSValue val = a->getIndex(go, i);
        if (takeException(vm, &out[0].value))
            return RJS_EXCEPTION;
        ++*count;
        bool ran = !plain;
        if (val.isObject() || val.isBigInt()) {
            ran = true;
            int32_t r = jsonToJSON(go, vm, val, toJSON, [&]() -> JSValue { return jsString(vm, String::number(i)); }, node);
            if (r == RJS_OK)
                r = jsonClassify(go, vm, val, node);
            if (r != RJS_OK) {
                out[0].value = node->value;
                return r;
            }
        } else if (int32_t r = jsonClassify(go, vm, val, node); r != RJS_OK) {
            out[0].value = node->value;
            return r;
        }
        if (ran)
            break;
    }
    return RJS_OK;
}

// An object's own enumerable properties by atom, getters run, in atom order:
// out[i] is 0 for one it does not have. A string value is also made into
// nodes[i]; anything else leaves nodes[i].kind RJS_JSON_UNREAD. RJS_BAD_ARG for
// a Proxy or a non-object, whose keys only a full walk reads right.
extern "C" int32_t rjs_json_fields(void* g, uint64_t obj, void* const* atoms, size_t n, uint64_t* out, RjsJsonNode* nodes)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JSValue base = JSValue::decode(obj);
    if (!base.isObject())
        return RJS_BAD_ARG;
    JSObject* o = asObject(base);
    if (o->type() == ProxyObjectType)
        return RJS_BAD_ARG;
    for (size_t i = 0; i < n; ++i) {
        const Identifier& id = *static_cast<Identifier*>(atoms[i]);
        PropertySlot slot(o, PropertySlot::InternalMethodType::GetOwnProperty);
        bool has = o->methodTable()->getOwnPropertySlot(o, go, id, slot);
        if (takeException(vm, out))
            return RJS_EXCEPTION;
        if (!has || (slot.attributes() & PropertyAttribute::DontEnum)) {
            out[i] = 0;
            continue;
        }
        JSValue r = slot.getValue(go, id);
        if (takeException(vm, out))
            return RJS_EXCEPTION;
        out[i] = JSValue::encode(r);
        nodes[i] = RjsJsonNode {};
        nodes[i].kind = RJS_JSON_UNREAD;
        if (r.isString()) {
            jsonString(go, asString(r), &nodes[i]);
            if (takeException(vm, out))
                return RJS_EXCEPTION;
        }
    }
    return RJS_OK;
}

namespace {

enum : uint8_t {
    BUILD_NULL = 0,
    BUILD_FALSE = 1,
    BUILD_TRUE = 2,
    BUILD_NUMBER = 3,
    BUILD_STRING = 4,
    BUILD_JSON = 5,
    BUILD_BYTES = 6,
    BUILD_ARRAY = 7,
    BUILD_OBJECT = 8,
    BUILD_FIELD = 9,
    BUILD_ENTRY = 10,
};

struct FieldAtom {
    Identifier id;
    std::optional<uint32_t> index;
};

struct FieldKeyHash {
    size_t operator()(const std::pair<uintptr_t, size_t>& k) const { return k.first * 31 + k.second; }
};

// Field names are `&'static str`s of the program: their atoms are made once
// per VM and kept until it is destroyed (an Identifier must not outlive its
// VM's lock).
using FieldAtoms = std::unordered_map<std::pair<uintptr_t, size_t>, std::unique_ptr<FieldAtom>, FieldKeyHash>;

struct FieldAtomRegistry {
    std::mutex lock;
    std::unordered_map<uint64_t, std::shared_ptr<FieldAtoms>> tables;
};

FieldAtomRegistry& fieldAtomRegistry()
{
    static auto* registry = new FieldAtomRegistry;
    return *registry;
}

std::shared_ptr<FieldAtoms> fieldAtomsFor(VM& vm)
{
    auto& registry = fieldAtomRegistry();
    std::lock_guard guard(registry.lock);
    auto& atoms = registry.tables[vm.identifier().toUInt64()];
    if (!atoms)
        atoms = std::make_shared<FieldAtoms>();
    return atoms;
}

void dropFieldAtoms(VM& vm)
{
    auto& registry = fieldAtomRegistry();
    std::lock_guard guard(registry.lock);
    registry.tables.erase(vm.identifier().toUInt64());
}

const FieldAtom& fieldAtom(VM& vm, FieldAtoms& atoms, const char* p, size_t n)
{
    auto key = std::make_pair(reinterpret_cast<uintptr_t>(p), n);
    auto it = atoms.find(key);
    if (it != atoms.end())
        return *it->second;
    auto s = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(p), n });
    auto atom = std::make_unique<FieldAtom>(FieldAtom { Identifier::fromString(vm, s), std::nullopt });
    atom->index = parseIndex(atom->id);
    return *atoms.emplace(key, std::move(atom)).first->second;
}

struct JsonBuilder {
    JSGlobalObject* go;
    VM& vm;
    const uint8_t* p;
    const uint8_t* end;
    JSValue blobs;
    std::shared_ptr<FieldAtoms> fieldNames { };
    // Short strings met in this build, reused: one cell for every "ok".
    struct Recent {
        const uint8_t* bytes;
        uint32_t len;
        JSString* cell;
    } recent[64] {};
    // Empty object structures by inline capacity, looked up once per build.
    Structure* empty[JSFinalObject::maxInlineCapacity + 1] {};
    // Field atoms met in this build, by the key's address.
    struct Field {
        uintptr_t ptr;
        size_t len;
        const FieldAtom* atom;
    } fields[64] {};
    // The structure an object of these field atoms, in this order, ended with: the next one is
    // made with it and filled by offset. Kept for one build, alive on this stack.
    static constexpr unsigned shapeMax = 16;
    struct Shape {
        uint32_t count;
        uintptr_t keys[shapeMax];
        Structure* structure;
        bool resolved;
        PropertyOffset offsets[shapeMax];
    } shapes[8] {};
    bool failed { false };

    const FieldAtom& field(uintptr_t ptr, size_t len)
    {
        Field& f = fields[(ptr >> 3) & 63];
        if (f.atom && f.ptr == ptr && f.len == len)
            return *f.atom;
        if (!fieldNames)
            fieldNames = fieldAtomsFor(vm);
        const FieldAtom& atom = fieldAtom(vm, *fieldNames, reinterpret_cast<const char*>(ptr), len);
        f = Field { ptr, len, &atom };
        return atom;
    }

    Shape& shapeSlot(const uintptr_t* keys, uint32_t count)
    {
        uintptr_t h = count;
        for (uint32_t i = 0; i < count; ++i)
            h = h * 31 + (keys[i] >> 3);
        return shapes[h & 7];
    }

    JSObject* emptyObject(uint32_t count)
    {
        unsigned capacity = std::min<unsigned>(std::max<unsigned>(count, 1), JSFinalObject::maxInlineCapacity);
        if (!empty[capacity])
            empty[capacity] = go->structureCache().emptyObjectStructureForPrototype(go, go->objectPrototype(), capacity);
        return constructEmptyObject(vm, empty[capacity]);
    }

    // An object of `count` FIELD keys that are not indices, values read first; null when the
    // encoding has anything else, with `p` back where it was.
    JSObject* shaped(uint32_t count)
    {
        const uint8_t* start = p;
        uintptr_t keys[shapeMax];
        const FieldAtom* atoms[shapeMax];
        JSValue values[shapeMax];
        for (uint32_t i = 0; i < count; ++i) {
            if (p >= end || *p != BUILD_FIELD) {
                p = start;
                return nullptr;
            }
            ++p;
            auto ptr = take<uintptr_t>();
            auto len = take<size_t>();
            if (failed)
                return nullptr;
            const FieldAtom& atom = field(ptr, len);
            if (atom.index) {
                p = start;
                return nullptr;
            }
            keys[i] = reinterpret_cast<uintptr_t>(&atom);
            atoms[i] = &atom;
            values[i] = value();
            if (failed)
                return nullptr;
        }
        Shape& shape = shapeSlot(keys, count);
        if (shape.structure && shape.count == count && std::equal(keys, keys + count, shape.keys)) {
            // The offsets are looked up when the shape is met a second time.
            for (uint32_t i = 0; i < count && !shape.resolved; ++i) {
                shape.offsets[i] = shape.structure->get(vm, atoms[i]->id);
                if (!isValidOffset(shape.offsets[i]))
                    shape.structure = nullptr;
            }
            shape.resolved = true;
            if (shape.structure) {
                JSObject* o = constructEmptyObject(vm, shape.structure);
                for (uint32_t i = 0; i < count; ++i)
                    o->putDirectOffset(vm, shape.offsets[i], values[i]);
                return o;
            }
        }
        JSObject* o = emptyObject(count);
        for (uint32_t i = 0; i < count; ++i)
            o->putDirect(vm, atoms[i]->id, values[i]);
        Structure* structure = o->structure();
        if (structure->isDictionary() || structure->outOfLineCapacity())
            return o;
        shape.count = count;
        shape.structure = structure;
        shape.resolved = false;
        std::copy(keys, keys + count, shape.keys);
        return o;
    }

    template<typename T> T take()
    {
        T v;
        if (end - p < static_cast<ptrdiff_t>(sizeof(T))) {
            failed = true;
            return T {};
        }
        std::memcpy(&v, p, sizeof(T));
        p += sizeof(T);
        return v;
    }

    std::span<const uint8_t> bytes()
    {
        uint32_t n = take<uint32_t>();
        if (failed || end - p < static_cast<ptrdiff_t>(n)) {
            failed = true;
            return {};
        }
        std::span<const uint8_t> s { p, n };
        p += n;
        return s;
    }

    JSString* string(std::span<const uint8_t> s)
    {
        if (s.empty())
            return jsEmptyString(vm);
        if (s.size() == 1 && s[0] < 0x80)
            return vm.smallStrings.singleCharacterString(s[0]);
        Recent* slot = nullptr;
        if (s.size() <= 24) {
            uint32_t h = 2166136261u;
            for (uint8_t c : s)
                h = (h ^ c) * 16777619u;
            slot = &recent[h & 63];
            if (slot->cell && slot->len == s.size() && !std::memcmp(slot->bytes, s.data(), s.size()))
                return slot->cell;
        }
        auto latin1 = std::span<const Latin1Character> { reinterpret_cast<const Latin1Character*>(s.data()), s.size() };
        JSString* cell = charactersAreAllASCII(latin1)
            ? jsString(vm, WTF::String(latin1))
            : jsString(vm, WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(s.data()), s.size() }));
        if (slot)
            *slot = Recent { s.data(), static_cast<uint32_t>(s.size()), cell };
        return cell;
    }

    JSValue value()
    {
        if (failed || p >= end) {
            failed = true;
            return {};
        }
        switch (*p++) {
        case BUILD_NULL:
            return jsNull();
        case BUILD_FALSE:
            return jsBoolean(false);
        case BUILD_TRUE:
            return jsBoolean(true);
        case BUILD_NUMBER:
            return jsNumber(take<double>());
        case BUILD_STRING:
            return string(bytes());
        case BUILD_JSON: {
            auto s = bytes();
            if (failed)
                return {};
            JSValue v = JSONParseWithException(go, WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(s.data()), s.size() }));
            if (!v)
                failed = true;
            return v;
        }
        case BUILD_BYTES: {
            uint32_t i = take<uint32_t>();
            if (failed || !isJSArray(blobs)) {
                failed = true;
                return {};
            }
            return blobs.get(go, i);
        }
        case BUILD_ARRAY: {
            uint32_t count = take<uint32_t>();
            if (failed)
                return {};
            if (!count)
                return constructEmptyArray(go, nullptr);
            MarkedArgumentBuffer items;
            for (uint32_t i = 0; i < count; ++i) {
                JSValue v = value();
                if (failed)
                    return {};
                items.append(v);
            }
            JSArray* a = items.hasOverflowed() ? nullptr : constructArray(go, go->arrayStructureForIndexingTypeDuringAllocation(ArrayWithContiguous), items);
            if (!a)
                failed = true;
            return a;
        }
        case BUILD_OBJECT: {
            uint32_t count = take<uint32_t>();
            if (failed)
                return {};
            if (count && count <= shapeMax) {
                if (JSObject* o = shaped(count))
                    return o;
                if (failed)
                    return {};
            }
            JSObject* o = emptyObject(count);
            for (uint32_t i = 0; i < count && !failed; ++i) {
                if (p >= end) {
                    failed = true;
                    break;
                }
                uint8_t tag = *p++;
                if (tag == BUILD_FIELD) {
                    auto ptr = take<uintptr_t>();
                    auto len = take<size_t>();
                    if (failed)
                        break;
                    const FieldAtom& atom = field(ptr, len);
                    JSValue v = value();
                    if (failed)
                        break;
                    if (atom.index)
                        o->putDirectIndex(go, *atom.index, v);
                    else
                        o->putDirect(vm, atom.id, v);
                } else if (tag == BUILD_ENTRY) {
                    auto s = bytes();
                    if (failed)
                        break;
                    auto name = WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(s.data()), s.size() });
                    JSValue v = value();
                    if (failed)
                        break;
                    o->putDirectMayBeIndex(go, Identifier::fromString(vm, name), v);
                } else
                    failed = true;
            }
            return failed ? JSValue() : JSValue(o);
        }
        default:
            failed = true;
            return {};
        }
    }
};

} // namespace

extern "C" int32_t rjs_plain_object(void* g, uint64_t value)
{
    auto* go = G(g);
    auto& vm = go->vm();
    RjsLock lock(vm);
    auto* object = dynamicDowncast<JSFinalObject>(JSValue::decode(value));
    if (!object)
        return 0;
    auto proto = object->getPrototypeDirect();
    return proto.isNull() || proto == go->objectPrototype();
}

extern "C" uint64_t rjs_row_shape(void* g, uint64_t proto, void* const* names, uint32_t n, uint32_t* offsets)
{
    auto* go = G(g);
    auto& vm = go->vm();
    RjsLock lock(vm);
    if (!n || n > JSFinalObject::maxInlineCapacity)
        return 0;
    auto base = JSValue::decode(proto);
    auto* prototype = base.isObject() ? asObject(base) : go->objectPrototype();
    auto* initial = go->structureCache().emptyObjectStructureForPrototype(go, prototype, n);
    auto* row = constructEmptyObject(vm, initial);
    for (uint32_t i = 0; i < n; ++i) {
        auto& id = *static_cast<Identifier*>(names[i]);
        if (parseIndex(id))
            return 0;
        row->putDirect(vm, id, jsUndefined());
    }
    auto* structure = row->structure();
    if (structure->isDictionary() || structure->outOfLineCapacity())
        return 0;
    for (uint32_t i = 0; i < n; ++i) {
        auto offset = structure->get(vm, *static_cast<Identifier*>(names[i]));
        if (!isValidOffset(offset))
            return 0;
        offsets[i] = offset;
    }
    return JSValue::encode(row);
}

extern "C" uint64_t rjs_row_make(void* g, uint64_t witness, const uint32_t* offsets, const uint64_t* values, uint32_t n)
{
    auto& vm = G(g)->vm();
    RjsLock lock(vm);
    auto* row = constructEmptyObject(vm, asObject(JSValue::decode(witness))->structure());
    for (uint32_t i = 0; i < n; ++i)
        row->putDirectOffset(vm, offsets[i], JSValue::decode(values[i]));
    return JSValue::encode(row);
}

// A value from the flat encoding the Rust side writes (tags above; numbers,
// lengths and counts little-endian; a field key the address and length of a
// string that lives as long as the process). `blobs`: an array whose element
// i is what BYTES i stands for.
extern "C" int32_t rjs_json_build(void* g, const uint8_t* code, size_t len, uint64_t blobs, uint64_t* out)
{
    JSGlobalObject* go = G(g);
    VM& vm = go->vm();
    RjsLock lock(vm);
    JsonBuilder b { go, vm, code, code + len, JSValue::decode(blobs) };
    JSValue v = b.value();
    if (takeException(vm, out))
        return RJS_EXCEPTION;
    if (b.failed || !v)
        return RJS_BAD_ARG;
    *out = JSValue::encode(v);
    return RJS_OK;
}

// ---------------------------------------------------------------------------
// Realms: a second global object in a live VM. It has its own microtask queue,
// its own unhandled rejections and its own share of the VM's deferred engine
// work, and the host runs all three itself, under a termination deadline.
// ---------------------------------------------------------------------------

#include <JavaScriptCore/MicrotaskQueueInlines.h>
#include <JavaScriptCore/SimpleMarkingConstraint.h>
#include <JavaScriptCore/TerminationDeadline.h>
#include <wtf/Deque.h>

namespace {

struct Deferred {
    Ref<DeferredWorkTimer::Ticket> ticket;
    DeferredWorkTimer::Task task;
    // The realm it was routed to; null while it waits to be routed.
    JSGlobalObject* realm;

    JSGlobalObject* targetGlobal() const
    {
        return !ticket->isCancelled() && ticket->isTargetObject() ? ticket->target()->globalObject() : nullptr;
    }
};

struct RealmState {
    Vector<Strong<JSPromise>> rejected;
};

// DeferredWorkTimer::doWork forbids execution in the whole VM when a task ends in a termination,
// so a VM with realms takes its deferred work (finalization callbacks, WebAssembly compilations,
// Atomics.waitAsync) out of the timer and runs each task in its own global's turn.
struct RealmHost {
    std::mutex lock;
    Vector<Deferred> queued;
    Deque<Deferred> ready;
    void (*wake)();
    HashMap<JSGlobalObject*, std::unique_ptr<RealmState>> realms;
};

std::atomic<const GlobalObjectMethodTable*> realmTable { nullptr };
std::mutex realmHostsLock;

std::unordered_map<uint64_t, RealmHost*>& realmHosts()
{
    static auto* hosts = new std::unordered_map<uint64_t, RealmHost*>;
    return *hosts;
}

inline bool isRealm(JSGlobalObject* global)
{
    auto* table = realmTable.load(std::memory_order_acquire);
    return table && global->globalObjectMethodTable() == table;
}

RealmHost* realmHostOf(VM& vm)
{
    if (!realmTable.load(std::memory_order_acquire))
        return nullptr;
    std::lock_guard guard(realmHostsLock);
    auto found = realmHosts().find(vm.identifier().toUInt64());
    return found == realmHosts().end() ? nullptr : found->second;
}

RealmHost& ensureRealmHost(VM& vm, void (*wake)())
{
    if (auto* host = realmHostOf(vm))
        return *host;
    auto* host = new RealmHost;
    host->wake = wake;
    vm.heap.addMarkingConstraint(makeUnique<SimpleMarkingConstraint>("Rjr"_s, "redjs realm work"_s,
        MAKE_MARKING_CONSTRAINT_EXECUTOR_PAIR(([host](auto& visitor) {
            std::lock_guard guard(host->lock);
            auto mark = [&](auto& work) {
                for (auto* cell : work.ticket->dependencies(true))
                    visitor.appendUnbarriered(cell);
            };
            for (auto& work : host->queued)
                mark(work);
            for (auto& work : host->ready)
                mark(work);
        })),
        ConstraintVolatility::GreyedByExecution));
    vm.deferredWorkTimer->onScheduleWorkSoon = [host](Ref<DeferredWorkTimer::Ticket>&& ticket, DeferredWorkTimer::Task&& task) {
        {
            std::lock_guard guard(host->lock);
            host->queued.append(Deferred { WTF::move(ticket), WTF::move(task), nullptr });
        }
        host->wake();
    };
    std::lock_guard guard(realmHostsLock);
    realmHosts().emplace(vm.identifier().toUInt64(), host);
    return *host;
}

RealmState* realmState(JSGlobalObject* global)
{
    auto* host = realmHostOf(global->vm());
    return host ? host->realms.get(global) : nullptr;
}

void realmRejectionTracker(JSGlobalObject* global, JSPromise* promise, JSPromiseRejectionOperation operation)
{
    auto* state = realmState(global);
    if (!state)
        return;
    if (operation == JSPromiseRejectionOperation::Reject)
        state->rejected.append(Strong<JSPromise>(global->vm(), promise));
    else
        state->rejected.removeFirstMatching([&](auto& held) { return held.get() == promise; });
}

// Runs one deferred task in `global`. False when it ended in a termination, which stays pending.
bool runDeferred(VM& vm, JSGlobalObject* global, Deferred& work)
{
    auto scope = DECLARE_TOP_EXCEPTION_SCOPE(vm);
    work.task(work.ticket.get());
    Exception* exception = scope.exception();
    if (!exception)
        return true;
    if (vm.isTerminationException(exception))
        return false;
    (void)scope.tryClearException();
    if (global)
        global->globalObjectMethodTable()->reportUncaughtExceptionAtEventLoop(global, exception);
    return true;
}

// The host's turn: its own tasks run now, a realm's wait for the realm's drain, a closed realm's
// are dropped.
void routeDeferred(VM& vm, RealmHost& host)
{
    {
        std::lock_guard guard(host.lock);
        host.queued.removeAllMatching([&](Deferred& work) {
            if (work.ticket->isCancelled())
                return true;
            if (!work.realm) {
                if (auto* target = work.targetGlobal(); target && isRealm(target))
                    work.realm = target;
            }
            if (work.realm)
                return !host.realms.contains(work.realm);
            host.ready.append(WTF::move(work));
            return true;
        });
    }
    // Keep the unrun tail rooted, including across a termination.
    while (true) {
        std::optional<Deferred> next;
        {
            std::lock_guard guard(host.lock);
            if (host.ready.isEmpty())
                return;
            next.emplace(host.ready.takeFirst());
        }
        if (!next->ticket->isCancelled() && !runDeferred(vm, next->targetGlobal(), *next))
            return;
    }
}

void routeHostDeferred(VM& vm)
{
    if (auto* host = realmHostOf(vm))
        routeDeferred(vm, *host);
}

void queueRealmOrVM(VM& vm, JSGlobalObject* global, QueuedTask&& task)
{
    if (isRealm(global))
        global->microtaskQueue().enqueue(WTF::move(task));
    else
        vm.queueMicrotask(WTF::move(task));
}
}

// A realm in `host`'s VM, with the module hooks of rjs_create_loader_context. `wake` is called from
// any thread when the VM has deferred engine work to route.
extern "C" void* rjs_realm_create(void* host, ResolveModule resolve, FetchModule fetch, ModuleMeta meta, ReportException report, void (*wake)())
{
    VM& vm = G(host)->vm();
    JSLockHolder lock(vm);
    static const ModuleMethods methods { {
        &JSGlobalObject::supportsRichSourceInfo, &JSGlobalObject::shouldInterruptScript,
        &JSGlobalObject::javaScriptRuntimeFlags, &JSGlobalObject::shouldInterruptScriptBeforeTimeout,
        nullptr, importForContext, resolveForContext, fetchForContext, metaForContext, nullptr,
        realmRejectionTracker, reportForContext,
        &JSGlobalObject::currentScriptExecutionOwner, &JSGlobalObject::scriptExecutionStatus,
        &JSGlobalObject::reportViolationForUnsafeEval, nullptr, nullptr, nullptr,
        &JSGlobalObject::deriveShadowRealmGlobalObject, &JSGlobalObject::codeForEval,
        &JSGlobalObject::canCompileStrings, &JSGlobalObject::trustedScriptStructure,
    }, resolve, fetch, meta, report };
    if (resolve != methods.resolve || fetch != methods.fetch || meta != methods.meta || report != methods.report || !wake)
        return nullptr;
    realmTable.store(&methods, std::memory_order_release);
    auto& realms = ensureRealmHost(vm, wake);
    auto* global = JSGlobalObject::createWithCustomMethodTable(vm, JSGlobalObject::createStructure(vm, jsNull()), &methods);
    global->setMicrotaskQueue(MicrotaskQueue::create(vm));
    realms.realms.add(global, std::make_unique<RealmState>());
    return const_cast<OpaqueJSContext*>(JSGlobalContextRetain(toGlobalRef(global)));
}

extern "C" int32_t rjs_is_realm(void* g)
{
    return isRealm(G(g)) ? 1 : 0;
}

// Only the current task's microtasks. Module linking also uses this inside the current deadline.
extern "C" int32_t rjs_realm_drain(void* g)
{
    JSGlobalObject* global = G(g);
    VM& vm = global->vm();
    RjsLock lock(vm);
    auto* host = realmHostOf(vm);
    if (!host || !host->realms.contains(global))
        return RJS_BAD_ARG;
#if REDJS_DEBUGGER
    if (rjsDebuggerIsPaused(vm))
        return RJS_OK;
#endif
    if (vm.hasPendingTermination())
        return RJS_EXCEPTION;
    global->microtaskQueue().performMicrotaskCheckpoint<false>(vm, [](JSGlobalObject*, JSGlobalObject*) { });
    return vm.hasPendingTermination() ? RJS_EXCEPTION : RJS_OK;
}

// 1 for one task, 0 for an empty queue, -1 for interruption. Rust checkpoints and renews between tasks.
extern "C" int32_t rjs_realm_run_deferred(void* g)
{
    JSGlobalObject* global = G(g);
    VM& vm = global->vm();
    RjsLock lock(vm);
    auto* host = realmHostOf(vm);
    if (!host || !host->realms.contains(global) || vm.hasPendingTermination())
        return -1;
#if REDJS_DEBUGGER
    if (rjsDebuggerIsPaused(vm))
        return 0;
#endif
    while (true) {
        std::optional<Deferred> next;
        {
            std::lock_guard guard(host->lock);
            auto at = host->queued.findIf([&](auto& work) { return work.realm == global; });
            if (at != notFound) {
                next.emplace(WTF::move(host->queued[at]));
                host->queued.removeAt(at);
            }
        }
        if (!next)
            return 0;
        if (!next->ticket->isCancelled())
            return runDeferred(vm, global, *next) ? 1 : -1;
    }
}

// The realm has queued microtasks, deferred work or rejections to report.
extern "C" int32_t rjs_realm_pending(void* g)
{
    JSGlobalObject* global = G(g);
    auto* host = realmHostOf(global->vm());
    auto* state = host ? host->realms.get(global) : nullptr;
    if (!state)
        return 0;
    if (!global->microtaskQueue().isEmpty() || !state->rejected.isEmpty())
        return 1;
    std::lock_guard guard(host->lock);
    return host->queued.containsIf([&](auto& work) { return work.realm == global; }) ? 1 : 0;
}

// The reasons of the realm's rejected promises that still have no handler, as an array; undefined
// when there are none.
extern "C" uint64_t rjs_realm_take_rejections(void* g)
{
    JSGlobalObject* global = G(g);
    VM& vm = global->vm();
    RjsLock lock(vm);
    auto* state = realmState(global);
    if (!state || state->rejected.isEmpty())
        return JSValue::encode(jsUndefined());
    auto rejected = std::exchange(state->rejected, { });
    MarkedArgumentBuffer reasons;
    for (auto& promise : rejected) {
        if (!promise->isHandled())
            reasons.append(promise->result());
    }
    if (reasons.isEmpty())
        return JSValue::encode(jsUndefined());
    auto scope = DECLARE_TOP_EXCEPTION_SCOPE(vm);
    auto* array = constructArray(global, static_cast<ArrayAllocationProfile*>(nullptr), reasons);
    if (scope.exception()) {
        (void)scope.tryClearException();
        return JSValue::encode(jsUndefined());
    }
    return JSValue::encode(array);
}

// Nothing of the realm runs again: its queue, deferred work and rejections are dropped. The caller
// then releases the context.
extern "C" void rjs_realm_close(void* g)
{
    JSGlobalObject* global = G(g);
    VM& vm = global->vm();
    RjsLock lock(vm);
    auto* host = realmHostOf(vm);
    if (!host)
        return;
    global->microtaskQueue().clear();
    std::unique_ptr<RealmState> state = host->realms.take(global);
    Vector<Deferred> dropped;
    {
        std::lock_guard guard(host->lock);
        host->queued.removeAllMatching([&](Deferred& work) {
            if ((work.realm ? work.realm : work.targetGlobal()) != global)
                return false;
            dropped.append(WTF::move(work));
            return true;
        });
    }
}

// A wall-clock limit on what runs next in `g`'s VM: past it, termination is requested.
extern "C" void* rjs_deadline_arm(void* g, double ms)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    return &vm.addTerminationDeadline(MonotonicTime::now() + Seconds::fromMilliseconds(ms)).leakRef();
}

extern "C" int32_t rjs_deadline_fired(void* deadline)
{
    return static_cast<TerminationDeadline*>(deadline)->didFire() ? 1 : 0;
}

// Ends the limit. 1 when it passed: the termination it requested is withdrawn and its exception
// cleared, so call it with no script of the VM on the stack.
extern "C" int32_t rjs_deadline_disarm(void* g, void* deadline)
{
    VM& vm = G(g)->vm();
    RjsLock lock(vm);
    Ref<TerminationDeadline> held = adoptRef(*static_cast<TerminationDeadline*>(deadline));
    held->cancel(vm);
    if (!held->didFire())
        return 0;
    vm.cancelTermination();
    auto scope = DECLARE_TOP_EXCEPTION_SCOPE(vm);
    scope.clearException();
    return 1;
}
