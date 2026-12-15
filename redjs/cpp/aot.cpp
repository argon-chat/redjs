// Native images are a separate execution backend, never a bytecode cache.
// Its compiler consumes the exact pinned Bun/WebKit wire schema.
#include "config.h"
#include <JavaScriptCore/JavaScript.h>
#include <JavaScriptCore/ExceptionScope.h>
#include <JavaScriptCore/AOTBuiltinTableBindings.h>
#include <JavaScriptCore/AOTDriver.h>
#include <JavaScriptCore/AOTCompileOptionWords.h>
#include <JavaScriptCore/AOTHost.h>
#include <JavaScriptCore/AOTImageLoading.h>
#include <JavaScriptCore/AOTFaultTable.h>
#include <JavaScriptCore/AOTImage.h>
#include <JavaScriptCore/WasmCodeInImage.h>
#include <wtf/AccessibleAddress.h>
#include <wtf/threads/Signals.h>
#include <JavaScriptCore/AOTModuleHost.h>
#include <JavaScriptCore/AOTRealmStartup.h>
#include <JavaScriptCore/AOTWireDiagnosticColumns.h>
#include <JavaScriptCore/APICast.h>
#include <JavaScriptCore/Completion.h>
#include <JavaScriptCore/Exception.h>
#include <JavaScriptCore/GlobalObjectMethodTable.h>
#include <JavaScriptCore/JSGlobalObjectInlines.h>
#include <JavaScriptCore/JSCInlines.h>
#include <JavaScriptCore/JSPromise.h>
#include <JavaScriptCore/MarkedBlockCage.h>
#include <JavaScriptCore/Options.h>
#include <JavaScriptCore/RuntimeFlags.h>
#include <JavaScriptCore/VM.h>
#include <wtf/text/StringBuilder.h>
#include <atomic>
#include <algorithm>
#include <cstring>
#include <memory>
#include <mutex>
#include <unordered_set>
#include <vector>
#include <utility>
#if defined(_WIN32)
#include <windows.h>
#else
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#include <climits>
#if defined(__APPLE__)
#include <dlfcn.h>
#include <mach-o/loader.h>
#include <mach/mach.h>
#include <mach/mach_vm.h>
#include <mach/vm_prot.h>
#include <pthread.h>
#include <signal.h>
#endif
#endif

using namespace JSC;
using namespace WTF;

extern "C" int32_t rjs_init(const char*);

namespace {
class AotCatchScope final : public ExceptionScope {
public:
    ALWAYS_INLINE AotCatchScope(VM& vm) : ExceptionScope(vm) { }
};
struct RjsAotCompilation {
    std::unique_ptr<AOT::CompileOutput> output;
    CString<char8_t> diagnostic;
};
std::atomic<bool> contextWasCreated { false };
std::atomic<bool> compilerInitialized { false };
std::once_flag nativeHelpersInitialized;
thread_local bool imageActive { false };
thread_local bool imageAdmitsHostFiles { false };
// Profile values are part of the loader ABI, never of the image ABI.
enum class MemoryProfile : uint32_t { Default = 0, Compact = 1 };
constexpr uint32_t noMemoryProfile = UINT32_MAX;
std::atomic<uint32_t> initializedMemoryProfile { noMemoryProfile };
thread_local MemoryProfile imageMemoryProfile { MemoryProfile::Default };
thread_local const void* initialImageView { nullptr };
thread_local std::unordered_set<JSGlobalObject*> startedRealms;
const AOT::ModuleHost moduleHost { };

void registerEmbeddingHost()
{
    // Engine-only mode locks built-ins during realm creation. A hosted realm
    // lets the embedder install Web APIs before hostDidCreateRealm() locks it.
    AOT::BuiltinBindings::bindNativeHelpersOfEngine();
    // registerHost() retains this process-lifetime set. Keep the engine helpers:
    // an empty host set would hide direct helpers used by compiled code.
    static const AOT::BuiltinBindingSet bindings {
        .directFunctions = AOT::BuiltinBindings::directFunctions(),
    };
    AOT::BuiltinBindings::registerHost(bindings);
}
void reportUncaught(JSGlobalObject*, Exception*)
{
    std::fprintf(stderr, "[redjs AOT] uncaught exception at event loop\n");
}

const GlobalObjectMethodTable methodTable {
    &JSGlobalObject::supportsRichSourceInfo,
    &JSGlobalObject::shouldInterruptScript,
    &JSGlobalObject::javaScriptRuntimeFlags,
    &JSGlobalObject::shouldInterruptScriptBeforeTimeout,
    nullptr, nullptr, nullptr, nullptr, nullptr, nullptr,
    &JSGlobalObject::promiseRejectionTracker,
    reportUncaught,
    &JSGlobalObject::currentScriptExecutionOwner,
    &JSGlobalObject::scriptExecutionStatus,
    &JSGlobalObject::reportViolationForUnsafeEval,
    nullptr, nullptr, nullptr,
    &JSGlobalObject::deriveShadowRealmGlobalObject,
    &JSGlobalObject::codeForEval,
    &JSGlobalObject::canCompileStrings,
    &JSGlobalObject::trustedScriptStructure,
    nullptr, nullptr, &moduleHost,
};
}

#if REDJS_AOT_COMPILER
extern "C" void* rjs_aot_compile(const uint8_t* program, size_t length, const uint8_t* identity)
{
    if ((!program && length) || !identity || imageActive || contextWasCreated.load(std::memory_order_acquire))
        return nullptr;
    compilerInitialized.store(true, std::memory_order_release);
    if (rjs_init(nullptr))
        return nullptr;
    // A front end that writes the program to a file puts the options it compiled with behind it.
    if (length > sizeof(AOT::Wire::CompileOptions)) {
        AOT::Wire::CompileOptions behind;
        std::memcpy(&behind, program + length - sizeof(behind), sizeof(behind));
        if (behind.size == sizeof(behind))
            length -= sizeof(behind);
    }
    auto compilation = std::make_unique<RjsAotCompilation>();
    auto options = AOT::makeDefaultCompileOptions();
#if REDJS_AOT_WIDE_REFERENCES
    options.target.referenceWidth = AOT::Wire::ReferenceWidth::Wide;
#else
    options.target.referenceWidth = AOT::Wire::ReferenceWidth::Narrow;
#endif
    options.target.imageForm = AOT::Wire::ImageForm::PositionIndependent;
    options.threadCount = 1;
    std::memcpy(options.executableIdentity.data(), identity, 16);
    compilation->output = AOT::compileProgram({ program, length }, options);
    StringBuilder messages;
    if (!compilation->output)
        messages.append("native compiler returned no output"_s);
    else {
        const auto& output = *compilation->output;
        auto text = output.section(AOT::Wire::ResultSection::Text);
        auto append = [&](AOT::Wire::TextRange range) {
            if (range.offset <= text.size() && range.length <= text.size() - range.offset)
                messages.append(String::fromUTF8ReplacingInvalidSequences(text.subspan(range.offset, range.length)));
            messages.append('\n');
        };
        for (const auto& record : output.records<AOT::Wire::UserDiagnosticRecord>(AOT::Wire::ResultSection::UserDiagnostics))
            append(record.message);
        for (const auto& record : output.records<AOT::Wire::InternalErrorRecord>(AOT::Wire::ResultSection::InternalErrors))
            append(record.message);
    }
    compilation->diagnostic = makeUTF8CString(messages.toString());
    return compilation.release();
}

static bool compiledWithoutErrors(const AOT::CompileOutput& output)
{
    if (!output.hasImage() || !output.section(AOT::Wire::ResultSection::InternalErrors).empty())
        return false;
    for (const auto& record : output.records<AOT::Wire::UserDiagnosticRecord>(AOT::Wire::ResultSection::UserDiagnostics)) {
        if (AOT::Wire::severityOf(record.kind) == AOT::Wire::DiagnosticSeverity::Error)
            return false;
    }
    return true;
}

extern "C" size_t rjs_aot_compilation_image(void* handle, const uint8_t** bytes)
{
    auto* compilation = static_cast<RjsAotCompilation*>(handle);
    if (!compilation || !compilation->output || !compiledWithoutErrors(*compilation->output))
        return 0;
    auto image = compilation->output->section(AOT::Wire::ResultSection::Image);
    *bytes = image.data();
    return image.size();
}

extern "C" size_t rjs_aot_compilation_entries(void* handle, const uint32_t** entries)
{
    auto* compilation = static_cast<RjsAotCompilation*>(handle);
    if (!compilation || !compilation->output)
        return 0;
    auto ids = compilation->output->records<uint32_t>(AOT::Wire::ResultSection::EntryModuleIds);
    *entries = ids.data();
    return ids.size();
}

extern "C" size_t rjs_aot_compilation_diagnostic(void* handle, const uint8_t** bytes)
{
    auto* compilation = static_cast<RjsAotCompilation*>(handle);
    if (!compilation)
        return 0;
    *bytes = reinterpret_cast<const uint8_t*>(compilation->diagnostic.data());
    return compilation->diagnostic.length();
}

extern "C" void rjs_aot_compilation_free(void* handle)
{
    delete static_cast<RjsAotCompilation*>(handle);
}
#endif

namespace {
// Both entry points transfer an owned file here. Only Accepted releases it
// and the view into the engine's process-lifetime borrow; every failure drops
// the RAII owners, including the cell-cage check before image publication.
struct OwnedHandle {
#if defined(_WIN32)
    HANDLE value;
    explicit OwnedHandle(HANDLE value) : value(value) { }
    OwnedHandle(const OwnedHandle&) = delete;
    OwnedHandle& operator=(const OwnedHandle&) = delete;
    ~OwnedHandle() { if (value && value != INVALID_HANDLE_VALUE) CloseHandle(value); }
    HANDLE release() { return std::exchange(value, INVALID_HANDLE_VALUE); }
#else
    int value;
    explicit OwnedHandle(int value) : value(value) { }
    OwnedHandle(const OwnedHandle&) = delete;
    OwnedHandle& operator=(const OwnedHandle&) = delete;
    ~OwnedHandle() { if (value >= 0) close(value); }
    int release() { return std::exchange(value, -1); }
#endif
};
struct OwnedView {
    void* value;
    size_t length;
    explicit OwnedView(void* value, size_t length) : value(value), length(length) { }
    OwnedView(const OwnedView&) = delete;
    OwnedView& operator=(const OwnedView&) = delete;
    ~OwnedView() {
#if defined(_WIN32)
        if (value) UnmapViewOfFile(value);
#else
        if (value) munmap(value, length);
#endif
    }
    void* release() { return std::exchange(value, nullptr); }
};
AOT::Wire::ImageVerdict checkLoad(uint32_t rawProfile)
{
    using AOT::Wire::ImageVerdict;
    if (rawProfile > static_cast<uint32_t>(MemoryProfile::Compact))
        return ImageVerdict::OptionsConflict;
    auto initializedProfile = initializedMemoryProfile.load(std::memory_order_acquire);
    if (initializedProfile != noMemoryProfile && initializedProfile != rawProfile)
        return ImageVerdict::OptionsConflict;
    if (contextWasCreated.load(std::memory_order_acquire))
        return ImageVerdict::OptionsConflict;
    if (compilerInitialized.load(std::memory_order_acquire))
        return ImageVerdict::OptionsConflict;
    return ImageVerdict::Accepted;
}
AOT::Wire::ImageVerdict initializeForImage(uint32_t rawProfile)
{
    using AOT::Wire::ImageVerdict;
    auto profile = static_cast<MemoryProfile>(rawProfile);
    auto initializedProfile = initializedMemoryProfile.load(std::memory_order_acquire);
    bool customized = false;
    Options::initialize([&] {
        customized = true;
        initializedMemoryProfile.store(rawProfile, std::memory_order_release);
        if (profile == MemoryProfile::Compact) {
            Options::structureHeapSizeInKB() = 262144;
            Options::markedBlockCageSizeInMB() = 1024;
        }
        Options::useAOT() = true;
        Options::useJIT() = false;
        Options::alwaysUseSharedArrayBuffer() = true;
        Options::useTemporal() = true;
        Options::useExplicitResourceManagement() = true;
        Options::useAwaitDictionary() = true;
#if REDJS_NO_WASM
        Options::useWasm() = false;
#endif
    });
    if (rjs_init(nullptr) || !Options::useAOT() || Options::useJIT()
        || (profile == MemoryProfile::Compact && ((!customized && initializedProfile != rawProfile)
            || Options::structureHeapSizeInKB() != 262144 || Options::markedBlockCageSizeInMB() != 1024))) {
        return ImageVerdict::OptionsConflict;
    }
    // Register the embedding host before any VM/realm exists, once even if an image is rejected.
    std::call_once(nativeHelpersInitialized, registerEmbeddingHost);
    return ImageVerdict::Accepted;
}
#if defined(_WIN32)
// What AOT::useImage does for an image in the executable's own sections, for one in the sections of
// another module the loader mapped (a container DLL): the engine looks for such images in the
// executable only. Windows images are position independent and their code needs no mapping of its
// own, so this is the check, the low pages, the protections, then create and publish.
const uint8_t* moduleBaseOf(const void* address)
{
    HMODULE module = nullptr;
    if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, static_cast<LPCWSTR>(address), &module))
        return nullptr;
    return reinterpret_cast<const uint8_t*>(module);
}
bool liesInOneSectionOf(const uint8_t* base, std::span<const uint8_t> range, bool executed)
{
    if (range.empty())
        return !executed;
    auto* headers = reinterpret_cast<const IMAGE_NT_HEADERS*>(base + reinterpret_cast<const IMAGE_DOS_HEADER*>(base)->e_lfanew);
    const IMAGE_SECTION_HEADER* sections = IMAGE_FIRST_SECTION(headers);
    for (unsigned index = 0; index < headers->FileHeader.NumberOfSections; ++index) {
        const IMAGE_SECTION_HEADER& section = sections[index];
        const uint8_t* start = base + section.VirtualAddress;
        if (range.data() < start || static_cast<uint64_t>(range.data() - start) >= section.Misc.VirtualSize)
            continue;
        if (range.size() > section.Misc.VirtualSize - static_cast<uint64_t>(range.data() - start) || (section.Characteristics & IMAGE_SCN_MEM_WRITE))
            return false;
        // As in the engine: on Windows the parts that are not executed may lie in an executable section.
        return !!(section.Characteristics & IMAGE_SCN_MEM_EXECUTE) == executed || !executed;
    }
    return false;
}
bool isExecuteRead(std::span<const uint8_t> code)
{
    MEMORY_BASIC_INFORMATION region;
    return VirtualQuery(code.data(), &region, sizeof(region)) && region.Protect == PAGE_EXECUTE_READ
        && static_cast<const uint8_t*>(region.BaseAddress) + region.RegionSize >= code.data() + code.size();
}
#elif defined(__APPLE__)
std::span<const uint8_t> mappedMachOImage(const void* address)
{
    Dl_info info;
    if (!dladdr(address, &info))
        return { };
    const auto* module = static_cast<const mach_header_64*>(info.dli_fbase);
    size_t page = WTF::pageSize();
    if (!module || module->magic != MH_MAGIC_64 || module->filetype != MH_DYLIB || module->sizeofcmds > page - sizeof(*module))
        return { };
    const segment_command_64* text = nullptr;
    const segment_command_64* metadata = nullptr;
    const segment_command_64* code = nullptr;
    const segment_command_64* data = nullptr;
    auto commands = std::span { reinterpret_cast<const uint8_t*>(module + 1), module->sizeofcmds };
    for (uint32_t index = 0; index < module->ncmds; ++index) {
        if (commands.size() < sizeof(load_command))
            return { };
        const auto* command = reinterpret_cast<const load_command*>(commands.data());
        if (command->cmdsize < sizeof(load_command) || command->cmdsize > commands.size() || command->cmdsize % 8)
            return { };
        if (command->cmd == LC_SEGMENT_64) {
            if (command->cmdsize < sizeof(segment_command_64))
                return { };
            const auto* segment = reinterpret_cast<const segment_command_64*>(command);
            auto setSegment = [&](const char* name, const segment_command_64*& target) {
                if (std::strncmp(name, segment->segname, sizeof(segment->segname)))
                    return true;
                if (target)
                    return false;
                target = segment;
                return true;
            };
            if (!setSegment("__TEXT", text) || !setSegment("__SKHDR", metadata)
                || !setSegment("__SKCODE", code) || !setSegment("__SKDATA", data))
                return { };
        }
        commands = commands.subspan(command->cmdsize);
    }
    auto valid = [&](const segment_command_64* segment, vm_prot_t protection) {
        return segment && segment->initprot == protection && segment->maxprot == protection
            && segment->vmsize && segment->vmsize == segment->filesize
            && !(segment->fileoff % page) && !(segment->vmaddr % page) && !(segment->filesize % page);
    };
    if (!commands.empty() || !text || text->fileoff || !valid(metadata, VM_PROT_READ)
        || !valid(code, VM_PROT_READ | VM_PROT_EXECUTE) || (data && !valid(data, VM_PROT_READ)))
        return { };
    auto directlyAfter = [](const segment_command_64& first, const segment_command_64& next) {
        return next.vmaddr >= first.vmaddr && next.vmaddr - first.vmaddr == first.vmsize
            && next.fileoff >= first.fileoff && next.fileoff - first.fileoff == first.filesize;
    };
    if (!directlyAfter(*text, *metadata) || !directlyAfter(*metadata, *code) || (data && !directlyAfter(*code, *data)))
        return { };
    const auto& last = data ? *data : *code;
    uintptr_t base = reinterpret_cast<uintptr_t>(module);
    uint64_t lastOffset = last.vmaddr - text->vmaddr;
    if (lastOffset > UINTPTR_MAX - base || last.vmsize > UINTPTR_MAX - base - lastOffset)
        return { };
    const auto* bytes = reinterpret_cast<const uint8_t*>(base + (metadata->vmaddr - text->vmaddr));
    const auto& header = *reinterpret_cast<const AOT::ImageHeader*>(bytes);
    size_t length = lastOffset - (metadata->vmaddr - text->vmaddr) + last.vmsize;
    if (header.size != length || header.codeOffset != metadata->vmsize || header.executableSize != code->vmsize)
        return { };
    return { bytes, length };
}
#endif

// The engine tells an image's data from heap storage by one range of addresses, which the first
// image sets to itself. Further images have to lie in it, so before any context exists the range
// grows over the modules that hold them, and what is free between those modules is reserved for
// the life of the process. Every module in the range is pinned: nothing but mapped modules and
// those reservations is ever in it, so heap storage never is.
std::span<const uint8_t> storageOfImages;
struct AdmissionReport {
    size_t foreignModulesPinned;
    size_t regionsReserved;
    size_t bytesReserved;
};
AdmissionReport lastAdmission { };
std::mutex lastAdmissionLock;
#if defined(_WIN32)
std::span<const uint8_t> moduleSpanOf(const uint8_t* address)
{
    const uint8_t* base = moduleBaseOf(address);
    if (!base)
        return { };
    auto* headers = reinterpret_cast<const IMAGE_NT_HEADERS*>(base + reinterpret_cast<const IMAGE_DOS_HEADER*>(base)->e_lfanew);
    return { base, headers->OptionalHeader.SizeOfImage };
}
bool pinModule(const uint8_t* base)
{
    HMODULE module = nullptr;
    return GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN, reinterpret_cast<LPCWSTR>(base), &module)
        && reinterpret_cast<const uint8_t*>(module) == base;
}
void releaseReservation(uint8_t* start, size_t)
{
    VirtualFree(start, 0, MEM_RELEASE);
}
#elif defined(__APPLE__)
const uint8_t* moduleBaseOf(const void* address)
{
    Dl_info info;
    if (!dladdr(address, &info))
        return nullptr;
    return static_cast<const uint8_t*>(info.dli_fbase);
}
// From the header to the end of the last segment. None for a library of the shared cache, whose
// segments lie apart.
std::span<const uint8_t> machOSpan(const uint8_t* base)
{
    const auto* header = reinterpret_cast<const mach_header_64*>(base);
    if (!header || header->magic != MH_MAGIC_64 || (header->flags & MH_DYLIB_IN_CACHE))
        return { };
    uint64_t low = UINT64_MAX;
    uint64_t high = 0;
    uint64_t text = UINT64_MAX;
    const auto* at = reinterpret_cast<const uint8_t*>(header + 1);
    for (uint32_t index = 0; index < header->ncmds; ++index) {
        const auto* command = reinterpret_cast<const load_command*>(at);
        if (command->cmd == LC_SEGMENT_64) {
            const auto* segment = reinterpret_cast<const segment_command_64*>(command);
            // __PAGEZERO maps nothing.
            if (segment->vmsize && (segment->initprot || segment->maxprot)) {
                low = std::min(low, segment->vmaddr);
                high = std::max(high, segment->vmaddr + segment->vmsize);
                if (!segment->fileoff && segment->filesize)
                    text = segment->vmaddr;
            }
        }
        at += command->cmdsize;
    }
    if (text == UINT64_MAX || low != text || high <= low)
        return { };
    return { base, static_cast<size_t>(high - low) };
}
std::span<const uint8_t> moduleSpanOf(const uint8_t* address)
{
    auto span = machOSpan(moduleBaseOf(address));
    if (span.empty() || address < span.data() || static_cast<size_t>(address - span.data()) >= span.size())
        return { };
    return span;
}
bool pinModule(const uint8_t* base)
{
    Dl_info info;
    if (!dladdr(base, &info) || info.dli_fbase != base || !info.dli_fname)
        return false;
    if (reinterpret_cast<const mach_header_64*>(base)->filetype == MH_EXECUTE)
        return true;
    // A reference that is never closed, on a library that cannot be unloaded anyway.
    void* handle = dlopen(info.dli_fname, RTLD_NOLOAD | RTLD_NODELETE);
    return handle && moduleBaseOf(base) == base;
}
void releaseReservation(uint8_t* start, size_t size)
{
    mach_vm_deallocate(mach_task_self(), reinterpret_cast<mach_vm_address_t>(start), size);
}
#endif
#if defined(_WIN32) || defined(__APPLE__)
// What lies between two modules that are to share the range.
struct Gap {
    std::vector<uint8_t*> reserved;
    std::vector<size_t> reservedSizes;
    std::vector<const uint8_t*> foreignModules;
    void release()
    {
        for (size_t index = 0; index < reserved.size(); ++index)
            releaseReservation(reserved[index], reservedSizes[index]);
        reserved.clear();
        reservedSizes.clear();
    }
};
#endif
#if defined(_WIN32)
// [from, to) holds only modules the loader tracks and free space, which is reserved. `known` are the
// modules already in the range; the others found are listed in `gap` to be pinned.
bool holdsOnlyModules(const uint8_t* from, const uint8_t* to, const std::vector<const uint8_t*>& known, Gap& gap)
{
    constexpr uintptr_t granule = 65536;
    for (const uint8_t* at = from; at < to;) {
        MEMORY_BASIC_INFORMATION region;
        if (!VirtualQuery(at, &region, sizeof(region)))
            return false;
        const uint8_t* end = std::min(static_cast<const uint8_t*>(region.BaseAddress) + region.RegionSize, to);
        if (region.State == MEM_FREE) {
            // What is left of a granule after a module cannot be allocated by anyone.
            auto* start = reinterpret_cast<uint8_t*>((reinterpret_cast<uintptr_t>(at) + granule - 1) & ~(granule - 1));
            if (start < end) {
                auto* reservation = static_cast<uint8_t*>(VirtualAlloc(start, end - start, MEM_RESERVE, PAGE_NOACCESS));
                if (!reservation)
                    return false;
                gap.reserved.push_back(reservation);
                gap.reservedSizes.push_back(static_cast<size_t>(end - start));
            }
        } else if (region.Type == MEM_IMAGE) {
            auto* base = static_cast<const uint8_t*>(region.AllocationBase);
            if (std::find(known.begin(), known.end(), base) == known.end()) {
                // A section mapped as an image that the loader does not track can be unmapped at any
                // time, and so can a module that is not pinned. Asked by its base: the view of some
                // system modules (D3D12Core.dll) runs past SizeOfImage, where the loader names none.
                if (moduleBaseOf(base) != base)
                    return false;
                if (std::find(gap.foreignModules.begin(), gap.foreignModules.end(), base) == gap.foreignModules.end())
                    gap.foreignModules.push_back(base);
            }
        } else
            return false;
        at = end;
    }
    return true;
}
#elif defined(__APPLE__)
bool reserve(const uint8_t* at, const uint8_t* end, Gap& into)
{
    mach_vm_address_t address = reinterpret_cast<mach_vm_address_t>(at);
    if (mach_vm_map(mach_task_self(), &address, static_cast<mach_vm_size_t>(end - at), 0, VM_FLAGS_FIXED,
            MEMORY_OBJECT_NULL, 0, false, VM_PROT_NONE, VM_PROT_NONE, VM_INHERIT_NONE) != KERN_SUCCESS)
        return false;
    into.reserved.push_back(const_cast<uint8_t*>(at));
    into.reservedSizes.push_back(static_cast<size_t>(end - at));
    return true;
}
// Walks [from, to): `free` gets each free range, `mapped` each mapped region at the cursor and says
// where to go on. Either stops the walk with false or null.
template<typename Free, typename Mapped>
bool walk(const uint8_t* from, const uint8_t* to, Free free, Mapped mapped)
{
    for (const uint8_t* at = from; at < to;) {
        mach_vm_address_t address = reinterpret_cast<mach_vm_address_t>(at);
        mach_vm_size_t size = 0;
        vm_region_basic_info_data_64_t info;
        mach_msg_type_number_t count = VM_REGION_BASIC_INFO_COUNT_64;
        mach_port_t object = MACH_PORT_NULL;
        // The region at `at`, or the first one above it.
        bool found = mach_vm_region(mach_task_self(), &address, &size, VM_REGION_BASIC_INFO_64,
            reinterpret_cast<vm_region_info_t>(&info), &count, &object) == KERN_SUCCESS;
        const uint8_t* start = found ? reinterpret_cast<const uint8_t*>(address) : to;
        if (start > at) {
            const uint8_t* end = std::min(start, to);
            if (!free(at, end))
                return false;
            at = end;
            continue;
        }
        const uint8_t* next = mapped(at, reinterpret_cast<const uint8_t*>(address + size));
        if (!next || next <= at)
            return false;
        at = next;
    }
    return true;
}
// Room for all the image dylibs of the process, reserved before dyld maps the first of them, so that
// they lie together; what dyld has not taken of it stays reserved here.
thread_local std::span<const uint8_t> room;
thread_local Gap roomLeft;
bool holdsOnlyModules(const uint8_t* from, const uint8_t* to, const std::vector<const uint8_t*>& known, Gap& gap)
{
    return walk(from, to, [&](const uint8_t* at, const uint8_t* end) { return reserve(at, end, gap); },
        [&](const uint8_t* at, const uint8_t*) -> const uint8_t* {
            for (size_t index = 0; index < roomLeft.reserved.size(); ++index) {
                const uint8_t* piece = roomLeft.reserved[index];
                if (at >= piece && at < piece + roomLeft.reservedSizes[index])
                    return piece + roomLeft.reservedSizes[index];
            }
            // Mapped memory is only allowed as part of a module dyld tracks.
            auto module = moduleSpanOf(at);
            if (module.empty())
                return nullptr;
            const uint8_t* base = module.data();
            if (std::find(known.begin(), known.end(), base) == known.end()
                && std::find(gap.foreignModules.begin(), gap.foreignModules.end(), base) == gap.foreignModules.end())
                gap.foreignModules.push_back(base);
            return base + module.size();
        });
}
#endif

#if defined(_WIN32) || defined(__APPLE__)
// Compiled code reaches its fault sites through these signals, on every thread that runs an image.
void unblockAccessFaults()
{
#if defined(__APPLE__)
    sigset_t accessFaults;
    sigemptyset(&accessFaults);
    sigaddset(&accessFaults, SIGSEGV);
    sigaddset(&accessFaults, SIGBUS);
    pthread_sigmask(SIG_UNBLOCK, &accessFaults, nullptr);
#endif
}
AOT::Wire::ImageVerdict useImageInModule(std::span<const uint8_t> bytes, const std::array<uint8_t, 16>& identity, bool further)
{
    using AOT::Wire::ImageVerdict;
    static Lock lock;
    Locker locker { lock };
    if (const auto* image = AOT::Image::find(bytes)) {
        AOT::Image::setCurrentOfThread(image);
        unblockAccessFaults();
        return ImageVerdict::Accepted;
    }
    if (further && (bytes.data() < storageOfImages.data() || bytes.size() > storageOfImages.size()
        || static_cast<size_t>(bytes.data() - storageOfImages.data()) > storageOfImages.size() - bytes.size()))
        return ImageVerdict::OutsideItsSegments;
    if (auto verdict = AOT::Image::check(bytes, identity); verdict != ImageVerdict::Accepted)
        return verdict;
    const auto& header = *reinterpret_cast<const AOT::ImageHeader*>(bytes.data());
    size_t page = WTF::pageSize();
    if (reinterpret_cast<uintptr_t>(bytes.data()) % page || header.codeOffset % page || header.size % page)
        return ImageVerdict::Misaligned;
    std::span<const uint8_t> executed = bytes.subspan(header.codeOffset, header.executableSize);
#if defined(_WIN32)
    const uint8_t* base = moduleBaseOf(bytes.data());
    size_t endOfExecutedPart = header.codeOffset + header.executableSize;
    if (!base || (!further && base == reinterpret_cast<const uint8_t*>(GetModuleHandleW(nullptr)))
        || moduleBaseOf(bytes.data() + header.size - 1) != base
        || !liesInOneSectionOf(base, bytes.first(header.codeOffset), false)
        || !liesInOneSectionOf(base, executed, true)
        || !liesInOneSectionOf(base, bytes.subspan(endOfExecutedPart, header.size - endOfExecutedPart), false))
        return ImageVerdict::OutsideItsSegments;
#else
#if !ENABLE(AOT_POSITION_INDEPENDENT_IMAGE)
#error "Mach-O image loading requires a position-independent AOT engine"
#endif
    auto mapped = mappedMachOImage(bytes.data());
    if (mapped.data() != bytes.data() || mapped.size() != bytes.size())
        return ImageVerdict::OutsideItsSegments;
#endif
    if (header.sections[static_cast<size_t>(AOT::ImageSection::FaultSites)].size && lowestAccessibleAddress() < AOT::FaultSite::reach)
        return ImageVerdict::LowPagesAccessible;
#if defined(_WIN32)
    if (!isExecuteRead(executed))
        return ImageVerdict::CannotMapCode;
#endif
    AOT::Image::publish(AOT::Image::create(bytes, executed.data()));
    const AOT::Image& image = *AOT::Image::current();
#if ENABLE(WEBASSEMBLY_OMGJIT)
    Wasm::CodeInImage::addImage(image.section<uint8_t>(AOT::ImageSection::WebAssemblyDirectory), image.webAssemblyCode());
#else
    UNUSED_PARAM(image);
#endif
    unblockAccessFaults();
    activateSignalHandlersFor(Signal::AccessFault);
    return ImageVerdict::Accepted;
}
#endif
// Without a file, the image must already lie in the sections of the executable's own module, or
// with `inModule` in those of a module the host loaded.
AOT::Wire::ImageVerdict useImageAt(std::span<const uint8_t> imageBytes, std::optional<AOT::ImageFile> file, const uint8_t* identity, uint32_t rawProfile, bool inModule = false, bool further = false)
{
    using AOT::Wire::ImageVerdict;
    auto initialized = initializeForImage(rawProfile);
    if (initialized != ImageVerdict::Accepted)
        return initialized;
    std::array<uint8_t, 16> expected;
    std::memcpy(expected.data(), identity, 16);
    // Validate before reading the header and before publishing a borrowed view.
    auto checked = AOT::Image::check(imageBytes, expected);
    if (checked != ImageVerdict::Accepted)
        return checked;
    const auto& header = *reinterpret_cast<const AOT::ImageHeader*>(imageBytes.data());
    if (!header.options.useWideReferences() && !MarkedBlockCage::require())
        return ImageVerdict::NeedsCellCage;
#if defined(_WIN32) || defined(__APPLE__)
    auto verdict = inModule ? useImageInModule(imageBytes, expected, further) : AOT::useImage(imageBytes, file, expected);
#else
    if (inModule)
        return ImageVerdict::Unsupported;
    auto verdict = AOT::useImage(imageBytes, file, expected);
#endif
    if (verdict != ImageVerdict::Accepted)
        return verdict;
    imageMemoryProfile = static_cast<MemoryProfile>(rawProfile);
    // The host runs its preludes and binds native globals before the entry: code the image has not seen.
    imageAdmitsHostFiles = AOT::Image::current() && AOT::Image::current()->loadsCodeOutsideImage();
    imageActive = true;
    return verdict;
}
uint32_t loadOwnedFile(decltype(OwnedHandle::value) owned, const uint8_t* identity, uint32_t rawProfile)
{
    using AOT::Wire::ImageVerdict;
    OwnedHandle file(owned);
    auto preflight = checkLoad(rawProfile);
    if (preflight != ImageVerdict::Accepted)
        return static_cast<uint32_t>(preflight);
    if (!identity)
        return static_cast<uint32_t>(ImageVerdict::CannotReadExecutable);
#if defined(_WIN32)
    LARGE_INTEGER size;
    if (!GetFileSizeEx(file.value, &size) || size.QuadPart <= 0)
        return static_cast<uint32_t>(ImageVerdict::Truncated);
    // Immutable metadata/input view; the engine maps executable regions and
    // writable private clones separately through this exact retained file.
    OwnedHandle mapping(CreateFileMappingW(file.value, nullptr, PAGE_READONLY, 0, 0, nullptr));
    auto fileSize = static_cast<size_t>(size.QuadPart);
    OwnedView view(mapping.value ? MapViewOfFile(mapping.value, FILE_MAP_READ, 0, 0, 0) : nullptr, fileSize);
#else
    struct stat metadata;
    if (fstat(file.value, &metadata) || !S_ISREG(metadata.st_mode) || metadata.st_size <= 0
        || static_cast<uint64_t>(metadata.st_size) > SIZE_MAX)
        return static_cast<uint32_t>(ImageVerdict::Truncated);
    auto fileSize = static_cast<size_t>(metadata.st_size);
    auto* mapped = mmap(nullptr, fileSize, PROT_READ, MAP_PRIVATE, file.value, 0);
    OwnedView view(mapped == MAP_FAILED ? nullptr : mapped, fileSize);
#endif
    if (!view.value)
        return static_cast<uint32_t>(ImageVerdict::CannotMapCode);
#if defined(_WIN32)
    auto descriptor = reinterpret_cast<intptr_t>(file.value);
#else
    auto descriptor = static_cast<intptr_t>(file.value);
#endif
    std::span<const uint8_t> imageBytes { static_cast<const uint8_t*>(view.value), fileSize };
    auto verdict = useImageAt(imageBytes, AOT::ImageFile { descriptor, 0 }, identity, rawProfile);
    if (verdict != ImageVerdict::Accepted)
        return static_cast<uint32_t>(verdict);
    initialImageView = view.release();
    file.release();
    return static_cast<uint32_t>(verdict);
}
}

extern "C" uint32_t rjs_aot_load_file_with_profile(const char16_t* path, size_t length, const uint8_t* identity, uint32_t rawProfile)
{
    auto verdict = checkLoad(rawProfile);
    if (verdict != AOT::Wire::ImageVerdict::Accepted)
        return static_cast<uint32_t>(verdict);
    if (!path || !identity)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
#if defined(_WIN32)
    std::wstring terminated(reinterpret_cast<const wchar_t*>(path), length);
    HANDLE file = CreateFileW(terminated.c_str(), GENERIC_READ | GENERIC_EXECUTE,
        FILE_SHARE_READ | FILE_SHARE_DELETE, nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (file == INVALID_HANDLE_VALUE)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
#else
    // The public C ABI keeps UTF-16 paths on every platform. Rust's Unix API
    // uses the descriptor entry point so non-UTF-8 filesystem paths also work.
    if (std::find(path, path + length, char16_t { 0 }) != path + length)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
    auto terminated = makeUTF8CString(String(std::span<const char16_t> { path, length }));
    int file = open(reinterpret_cast<const char*>(terminated.data()), O_RDONLY | O_CLOEXEC);
    if (file < 0)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
#endif
    return loadOwnedFile(file, identity, rawProfile);
}

// An image the OS loader mapped as sections of the executable itself: used in place, never copied.
extern "C" uint32_t rjs_aot_load_mapped_with_profile(const uint8_t* bytes, size_t length, const uint8_t* identity, uint32_t rawProfile)
{
    auto verdict = checkLoad(rawProfile);
    if (verdict != AOT::Wire::ImageVerdict::Accepted)
        return static_cast<uint32_t>(verdict);
    if (!bytes || !length || !identity)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
    verdict = useImageAt({ bytes, length }, std::nullopt, identity, rawProfile);
    if (verdict == AOT::Wire::ImageVerdict::Accepted)
        initialImageView = bytes;
    return static_cast<uint32_t>(verdict);
}

#if defined(__APPLE__)
extern "C" size_t rjs_aot_macho_image_at(const void* anchor, const uint8_t** bytes)
{
    auto image = mappedMachOImage(anchor);
    *bytes = image.data();
    return image.size();
}
#endif

// An image the OS loader mapped as sections of a module the host loaded, such as a container DLL.
extern "C" uint32_t rjs_aot_load_module_with_profile(const uint8_t* bytes, size_t length, const uint8_t* identity, uint32_t rawProfile)
{
    auto verdict = checkLoad(rawProfile);
    if (verdict != AOT::Wire::ImageVerdict::Accepted)
        return static_cast<uint32_t>(verdict);
    if (!bytes || !length || !identity)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
    verdict = useImageAt({ bytes, length }, std::nullopt, identity, rawProfile, true);
    if (verdict == AOT::Wire::ImageVerdict::Accepted)
        initialImageView = bytes;
    return static_cast<uint32_t>(verdict);
}

// Makes room for the images of `count` modules the host has loaded, next to the image this thread
// runs. Called once, before any context exists. `admitted[i]` says whether image `i` can be loaded
// later; one is refused when anything but modules lies between it and the first image.
extern "C" size_t rjs_aot_admit_further_images(const uint8_t* const* images, const size_t* lengths, size_t count, uint8_t* admitted)
{
    for (size_t index = 0; index < count; ++index)
        admitted[index] = 0;
#if defined(_WIN32) || defined(__APPLE__)
    if (!imageActive || contextWasCreated.load(std::memory_order_acquire) || !storageOfImages.empty() || !initialImageView)
        return 0;
    auto first = moduleSpanOf(static_cast<const uint8_t*>(initialImageView));
    if (first.empty())
        return 0;
    const uint8_t* low = first.data();
    const uint8_t* high = first.data() + first.size();
    std::vector<std::pair<std::span<const uint8_t>, size_t>> modules;
    for (size_t index = 0; index < count; ++index) {
        auto module = images[index] ? moduleSpanOf(images[index]) : std::span<const uint8_t> { };
        if (!module.empty() && moduleBaseOf(images[index] + lengths[index] - 1) == module.data())
            modules.push_back({ module, index });
    }
    // Nearest first, so a module that cannot be reached costs only those beyond it.
    std::sort(modules.begin(), modules.end(), [&](const auto& a, const auto& b) {
        auto distance = [&](std::span<const uint8_t> module) {
            return module.data() < low ? static_cast<size_t>(low - module.data()) : static_cast<size_t>(module.data() - low);
        };
        return distance(a.first) < distance(b.first);
    });
    std::vector<const uint8_t*> known { first.data() };
    AdmissionReport report { };
    size_t admittedCount = 0;
    for (const auto& [module, index] : modules) {
        const uint8_t* start = module.data();
        const uint8_t* end = start + module.size();
        bool inRange = std::find(known.begin(), known.end(), start) != known.end();
        Gap gap;
        bool fits = inRange
            || ((start >= low || holdsOnlyModules(end, low, known, gap)) && (end <= high || holdsOnlyModules(high, start, known, gap)));
        if (fits && !inRange) {
            fits = pinModule(start);
            for (auto* foreign : gap.foreignModules)
                fits = fits && pinModule(foreign);
        }
        if (!fits) {
            gap.release();
            continue;
        }
        if (!inRange) {
            if (known.size() == 1 && !pinModule(first.data())) {
                gap.release();
                continue;
            }
            known.push_back(start);
            known.insert(known.end(), gap.foreignModules.begin(), gap.foreignModules.end());
            report.foreignModulesPinned += gap.foreignModules.size();
            report.regionsReserved += gap.reserved.size();
            for (size_t size : gap.reservedSizes)
                report.bytesReserved += size;
        }
        low = std::min(low, start);
        high = std::max(high, end);
        admitted[index] = 1;
        ++admittedCount;
    }
#if defined(__APPLE__)
    // What is left of the room between the admitted modules stays reserved with the range.
    for (size_t index = 0; index < roomLeft.reserved.size(); ++index) {
        uint8_t* piece = roomLeft.reserved[index];
        size_t size = roomLeft.reservedSizes[index];
        if (piece >= low && piece + size <= high) {
            ++report.regionsReserved;
            report.bytesReserved += size;
        } else
            releaseReservation(piece, size);
    }
    roomLeft = { };
    room = { };
#endif
    {
        std::lock_guard guard(lastAdmissionLock);
        lastAdmission = report;
    }
    storageOfImages = { low, static_cast<size_t>(high - low) };
    JSCellButterfly::setStorageOutsideHeap(storageOfImages);
    return admittedCount;
#else
    UNUSED_PARAM(images);
    UNUSED_PARAM(lengths);
    return 0;
#endif
}

// What the last rjs_aot_admit_further_images added to the range besides the admitted modules.
extern "C" void rjs_aot_admission_report(size_t* foreignModulesPinned, size_t* regionsReserved, size_t* bytesReserved)
{
    AdmissionReport report;
    {
        std::lock_guard guard(lastAdmissionLock);
        report = lastAdmission;
    }
    *foreignModulesPinned = report.foreignModulesPinned;
    *regionsReserved = report.regionsReserved;
    *bytesReserved = report.bytesReserved;
}

#if defined(__APPLE__)
// Reserves `size` bytes of room for the image dylibs the thread maps next, before the first of them.
extern "C" bool rjs_aot_macho_reserve_room(size_t size)
{
    if (!room.empty() || !storageOfImages.empty() || !size)
        return false;
    mach_vm_address_t address = 0;
    size_t page = WTF::pageSize();
    size = (size + page - 1) / page * page;
    if (mach_vm_map(mach_task_self(), &address, size, 0, VM_FLAGS_ANYWHERE, MEMORY_OBJECT_NULL, 0, false,
            VM_PROT_NONE, VM_PROT_NONE, VM_INHERIT_NONE) != KERN_SUCCESS)
        return false;
    room = { reinterpret_cast<const uint8_t*>(address), size };
    roomLeft.reserved = { reinterpret_cast<uint8_t*>(address) };
    roomLeft.reservedSizes = { size };
    return true;
}

// For one dlopen, until rjs_aot_macho_close_room: dyld maps a library into the lowest free range
// that holds it, so every free range below the room is taken and the room is freed.
extern "C" void* rjs_aot_macho_open_room()
{
    if (room.empty() || !storageOfImages.empty())
        return nullptr;
    auto below = std::make_unique<Gap>();
    walk(nullptr, room.data(), [&](const uint8_t* at, const uint8_t* end) {
        reserve(at, end, *below);
        return true;
    }, [](const uint8_t*, const uint8_t* end) { return end; });
    roomLeft.release();
    return below.release();
}

extern "C" void rjs_aot_macho_close_room(void* handle)
{
    std::unique_ptr<Gap> below(static_cast<Gap*>(handle));
    if (!below)
        return;
    walk(room.data(), room.data() + room.size(), [](const uint8_t* at, const uint8_t* end) {
        reserve(at, end, roomLeft);
        return true;
    }, [](const uint8_t*, const uint8_t* end) { return end; });
    below->release();
}
#endif

// One of the admitted images, for the calling thread: the contexts this thread makes afterwards
// run it, and those of other threads keep theirs.
extern "C" uint32_t rjs_aot_load_further_on_thread(const uint8_t* bytes, size_t length, const uint8_t* identity)
{
    using AOT::Wire::ImageVerdict;
#if defined(_WIN32) || defined(__APPLE__)
    auto profile = initializedMemoryProfile.load(std::memory_order_acquire);
    if (profile == noMemoryProfile || compilerInitialized.load(std::memory_order_acquire) || imageActive)
        return static_cast<uint32_t>(ImageVerdict::OptionsConflict);
    if (!bytes || !length || !identity)
        return static_cast<uint32_t>(ImageVerdict::CannotReadExecutable);
    auto verdict = useImageAt({ bytes, length }, std::nullopt, identity, profile, true, true);
    if (verdict == ImageVerdict::Accepted)
        initialImageView = bytes;
    return static_cast<uint32_t>(verdict);
#else
    UNUSED_PARAM(bytes);
    UNUSED_PARAM(length);
    UNUSED_PARAM(identity);
    return static_cast<uint32_t>(ImageVerdict::Unsupported);
#endif
}

// For a thread whose contexts run no image, in a process that has one.
extern "C" void rjs_aot_use_no_image_on_thread()
{
    if (!imageActive && AOT::Image::isRegistered())
        AOT::Image::disableOnThisThread();
}

extern "C" uint32_t rjs_aot_load_handle_with_profile(intptr_t rawFile, const uint8_t* identity, uint32_t rawProfile)
{
    auto verdict = checkLoad(rawProfile);
    if (verdict != AOT::Wire::ImageVerdict::Accepted)
        return static_cast<uint32_t>(verdict);
    if (!identity)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
#if defined(_WIN32)
    HANDLE original = reinterpret_cast<HANDLE>(rawFile);
    if (!original || original == INVALID_HANDLE_VALUE)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
    HANDLE duplicate = INVALID_HANDLE_VALUE;
    if (!DuplicateHandle(GetCurrentProcess(), original, GetCurrentProcess(), &duplicate, 0, FALSE, DUPLICATE_SAME_ACCESS))
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
#else
    if (rawFile < 0 || rawFile > INT_MAX)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
    int duplicate = fcntl(static_cast<int>(rawFile), F_DUPFD_CLOEXEC, 0);
    if (duplicate < 0)
        return static_cast<uint32_t>(AOT::Wire::ImageVerdict::CannotReadExecutable);
#endif
    return loadOwnedFile(duplicate, identity, rawProfile);
}

// Retain the original C loader ABI and its engine-default capacity policy.
extern "C" uint32_t rjs_aot_load_file(const char16_t* path, size_t length, const uint8_t* identity)
{
    return rjs_aot_load_file_with_profile(path, length, identity, static_cast<uint32_t>(MemoryProfile::Default));
}

extern "C" uint32_t rjs_aot_memory_settings(uint64_t* structureHeapKB, uint64_t* cellCageMB, uint32_t* readOnly)
{
    if (!imageActive)
        return noMemoryProfile;
    if (structureHeapKB)
        *structureHeapKB = Options::structureHeapSizeInKB();
    if (cellCageMB)
        *cellCageMB = Options::markedBlockCageSizeInMB();
    if (readOnly) {
#if defined(_WIN32)
        MEMORY_BASIC_INFORMATION info { };
        *readOnly = VirtualQuery(initialImageView, &info, sizeof(info)) == sizeof(info)
            && info.Protect == PAGE_READONLY;
#else
        *readOnly = initialImageView != nullptr; // OwnedView was mapped PROT_READ.
#endif
    }
    return static_cast<uint32_t>(imageMemoryProfile);
}

extern "C" void* rjs_aot_create_context()
{
    contextWasCreated.store(true, std::memory_order_release);
    if (!imageActive)
        return nullptr;
    Ref<VM> vm = VM::createContextGroup();
    JSLockHolder lock(vm.ptr());
    auto* global = JSGlobalObject::createWithCustomMethodTable(vm.get(),
        JSGlobalObject::createStructure(vm.get(), jsNull()), &methodTable);
    // Custom embedding realms must apply the image's own evaluation policy,
    // just as the engine's normal host does. This is a no-op for images that
    // explicitly admit unknown JavaScript; closed images keep JS eval disabled.
    AOT::rejectEvaluationUnlessAllowed(global);
    startedRealms.erase(global);
    return const_cast<OpaqueJSContext*>(JSGlobalContextRetain(toGlobalRef(global)));
}

extern "C" int32_t rjs_aot_run(void* context, uint32_t module, uint64_t* result)
{
    if (!context || !module || !imageActive)
        return 2;
    const auto* image = AOT::Image::current();
    if (!image || module > image->programTables().modules().size() || !image->programTables().modules()[module - 1].isEntryPoint())
        return 2;
    auto* global = static_cast<JSGlobalObject*>(context);
    auto& vm = global->vm();
    JSLockHolder lock(vm);
    // As glue.cpp's forbidsExecution: a terminated agent enters no script.
    if (vm.executionForbidden()) {
        *result = JSValue::encode(vm.ensureTerminationException()->value());
        return 1;
    }
    AotCatchScope scope(vm);
    if (startedRealms.insert(global).second)
        AOT::hostDidCreateRealm(global);
    auto* promise = AOT::importModule(global, AOT::ModuleID(module - 1), std::nullopt);
    if (scope.exception()) {
        *result = JSValue::encode(scope.exception()->value());
        (void)scope.tryClearException();
        return 1;
    }
    vm.drainMicrotasks();
    if (promise->status() == JSPromise::Status::Rejected) {
        *result = JSValue::encode(promise->result());
        return 1;
    }
    *result = JSValue::encode(promise);
    return promise->status() == JSPromise::Status::Pending ? 3 : 0;
}

extern "C" int32_t rjs_aot_is_active()
{
    return imageActive ? 1 : 0;
}

extern "C" int32_t rjs_aot_admits_host_files()
{
    return imageActive && imageAdmitsHostFiles ? 1 : 0;
}

extern "C" int32_t rjs_aot_has_closed_library()
{
    const auto* image = imageActive ? AOT::Image::current() : nullptr;
    return image && image->isBuiltWithLibrary() && !image->allowsLibrarySource()
        && !image->admitsUnknownJavaScript() && !image->loadsCodeOutsideImage();
}

extern "C" void rjs_aot_forget_context(void* context)
{
    startedRealms.erase(static_cast<JSGlobalObject*>(context));
}
