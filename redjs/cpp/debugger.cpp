// The JavaScript debugger (feature `debugger`): a JSC::Debugger whose pause is a call to the
// embedder. src/debugger.rs is the API over it and holds what is not the engine's: which breakpoint
// a location belongs to, the scripts' names, the handles.
//
// DebuggerScope.h and DebuggerLocation.h are missing from the prebuilt; cpp/debugger has them from
// the pinned commit, and build.rs refuses to compile them against another engine.

#include <JavaScriptCore/JavaScript.h>
#include <JavaScriptCore/APICast.h>
#include <JavaScriptCore/JSCInlines.h>
#include <JavaScriptCore/AOTCompiledCaller.h>
#include <JavaScriptCore/AbstractModuleRecord.h>
#include <JavaScriptCore/Breakpoint.h>
#include <JavaScriptCore/CallFrameInlines.h>
#include <JavaScriptCore/CodeBlock.h>
#include <JavaScriptCore/Debugger.h>
#include <JavaScriptCore/DebuggerCallFrame.h>
#include <JavaScriptCore/DebuggerScope.h>
#include <JavaScriptCore/DeferGC.h>
#include <JavaScriptCore/ErrorInstance.h>
#include <JavaScriptCore/FunctionExecutable.h>
#include <JavaScriptCore/GetterSetter.h>
#include <JavaScriptCore/HeapIterationScope.h>
#include <JavaScriptCore/Instruction.h>
#include <JavaScriptCore/InstructionStream.h>
#include <JavaScriptCore/Interpreter.h>
#include <JavaScriptCore/JSArray.h>
#include <JavaScriptCore/JSArrayBufferView.h>
#include <JavaScriptCore/JSAsyncFunctionGenerator.h>
#include <JavaScriptCore/JSAsyncGenerator.h>
#include <JavaScriptCore/JSBigInt.h>
#include <JavaScriptCore/JSCallee.h>
#include <JavaScriptCore/JSFunction.h>
#include <JavaScriptCore/JSGenerator.h>
#include <JavaScriptCore/JSGlobalLexicalEnvironment.h>
#include <JavaScriptCore/JSGlobalObject.h>
#include <JavaScriptCore/JSLexicalEnvironment.h>
#include <JavaScriptCore/JSLock.h>
#include <JavaScriptCore/JSModuleEnvironment.h>
#include <JavaScriptCore/JSModuleRecord.h>
#include <JavaScriptCore/JSWithScope.h>
#include <JavaScriptCore/MarkedSpaceInlines.h>
#include <JavaScriptCore/ParserModes.h>
#include <JavaScriptCore/ProxyObject.h>
#include <JavaScriptCore/SourceProvider.h>
#include <JavaScriptCore/SparseArrayValueMap.h>
#include <JavaScriptCore/StackFrame.h>
#include <JavaScriptCore/StackVisitor.h>
#include <JavaScriptCore/Strong.h>
#include <JavaScriptCore/StrongInlines.h>
#include <JavaScriptCore/Symbol.h>
#include <JavaScriptCore/SymbolTable.h>
#include <JavaScriptCore/TopExceptionScope.h>
#include <JavaScriptCore/VM.h>
#include <JavaScriptCore/VMEntryScope.h>
#include <JavaScriptCore/VMTrapsInlines.h>
#include <JavaScriptCore/Weak.h>
#include <JavaScriptCore/WeakInlines.h>
#include <wtf/HashMap.h>
#include <wtf/Scope.h>
#include <wtf/ScopedLambda.h>
#include <wtf/text/WTFString.h>
#include <algorithm>
#include <atomic>

#include "debugger.h"

using namespace JSC;

namespace {

// An explicit instantiation may name a private member; the friend it defines hands it out.
template<typename Tag, auto Member>
struct Reveal {
    friend constexpr auto reveal(Tag) { return Member; }
};
#define RJS_REVEAL(tag, member) \
    struct tag { \
        friend constexpr auto reveal(tag); \
    }; \
    template struct Reveal<tag, &member>;

RJS_REVEAL(PauseOnFrame, JSC::Debugger::m_pauseOnCallFrame)
RJS_REVEAL(CurrentFrame, JSC::Debugger::m_currentCallFrame)
RJS_REVEAL(AwaitTimer, JSC::Debugger::m_abandonPauseInAwaitTimer)
RJS_REVEAL(Attached, JSC::Debugger::m_globalObjects)
RJS_REVEAL(SetSteppingMode, JSC::Debugger::setSteppingMode)
RJS_REVEAL(MachineFrame, DebuggerCallFrame::m_validMachineFrame)
RJS_REVEAL(ScopeOf, DebuggerScope::m_scope)
#undef RJS_REVEAL

struct Status {
    enum : int32_t { Ok = 0, Threw = 1, BadArg = 2, Stale = 3, NoPlace = 4, Occupied = 5, Unknown = 6, ReadOnly = 7, Uninitialized = 8, Stopped = 9 };
};
struct Reason {
    enum : uint32_t { Step = 0, AtBreakpoint = 1, AtException = 2, AtStatement = 3, Requested = 4, Here = 5 };
};
struct Action {
    enum : uint32_t { Continue = 0, Into = 1, Over = 2, Out = 3 };
};
struct ScopeKind {
    enum : uint32_t { Closure = 0, Block = 1, Catch = 2, With = 3, FunctionName = 4, Module = 5, Script = 6, Global = 7 };
};
struct Mode {
    enum : uint32_t { Wanted = 1, AllExceptions = 2, UncaughtExceptions = 4, Statements = 8, Suppressed = 16 };
};
struct Flag {
    enum : uint32_t { Enumerable = 1, Writable = 2, Configurable = 4, IsSymbol = 8, Internal = 16, Accessor = 32, Native = 64 };
};
struct Kind {
    enum : uint32_t { Undefined = 0, Null = 1, Boolean = 2, Number = 3, String = 4, Symbol = 5, BigInt = 6, Function = 7, Object = 8 };
};

constexpr BreakpointID specialBreakpoint = 1;
constexpr unsigned longestText = 200;
// Digits of a BigInt whose decimal text is short enough to make.
constexpr unsigned longestBigInt = 32;

struct Text {
    const void* data;
    uint32_t length;
    uint32_t is8Bit;
};

Text text(StringView view)
{
    if (view.isEmpty())
        return { nullptr, 0, 1 };
    if (view.is8Bit())
        return { view.span8().data(), view.length(), 1 };
    return { view.span16().data(), view.length(), 0 };
}

WTF::String fromRust(const char* data, size_t length)
{
    return WTF::String::fromUTF8(std::span<const char8_t> { reinterpret_cast<const char8_t*>(data), length });
}

struct ScriptInfo {
    uint32_t id;
    uint32_t isModule;
    int32_t startLine;
    int32_t startColumn;
    int32_t endLine;
    int32_t endColumn;
    Text url;
    Text sourceURL;
    Text sourceMapURL;
};

struct Hooks {
    void (*parsed)(void* data, void* global, const ScriptInfo*);
    void (*dropped)(void* data, uint32_t script);
    uint32_t (*paused)(void* data, void* global, uint64_t pause, uint32_t reason, uint64_t breakpoint);
    void (*logged)(void* data, void* global, uint64_t breakpoint, uint64_t value);
    void (*failed)(void* data, void* global, uint64_t breakpoint, uint64_t error);
};

struct Preview {
    uint64_t size;
    uint32_t handle;
    uint32_t kind;
    Text className;
    Text text;
};

struct FrameInfo {
    uint32_t index;
    uint32_t script;
    int32_t line;
    int32_t column;
    Text function;
    Text url;
};

struct ScopeInfo {
    uint32_t kind;
    uint32_t isLocal;
    uint32_t object;
    uint32_t script;
    int32_t line;
    int32_t column;
    Text name;
};

struct VariableInfo {
    Text name;
    uint32_t isReadOnly;
    uint32_t isInitialized;
    Preview value;
};

struct PropertyInfo {
    Text name;
    uint32_t flags;
    uint32_t getter;
    uint32_t setter;
    uint32_t reserved;
    Preview value;
};

struct Described {
    WTF::String className;
    WTF::String text;
    Preview out;
};

std::atomic<unsigned> debuggerCount { 0 };
bool trapInstalled = false;
thread_local unsigned pausesOnThread = 0;

class RjsDebugger;
thread_local RjsDebugger* debuggersOfThread = nullptr;

bool isGeneratorBody(CodeBlock* codeBlock)
{
    auto mode = codeBlock->unlinkedCodeBlock()->parseMode();
    return isGeneratorOrAsyncFunctionBodyParseMode(mode) || mode == SourceParseMode::ModuleEvaluateMode;
}

CodeBlock* codeBlockOf(CallFrame* frame)
{
    if (!frame || frame->isEmptyTopLevelCallFrameForDebugger() || frame->isNativeCalleeFrame())
        return nullptr;
    return frame->codeBlock();
}

// What a body that suspends is resumed through: the same object for every activation of one call.
JSObject* suspendedCallOf(CallFrame* frame)
{
    auto* codeBlock = codeBlockOf(frame);
    if (!codeBlock || !isGeneratorBody(codeBlock) || !frame->argumentCount())
        return nullptr;
    JSValue generator = frame->uncheckedArgument(0);
    return generator && generator.isObject() ? asObject(generator) : nullptr;
}

bool mayResume(JSObject* call)
{
    auto unfinished = [](JSValue state) {
        return state && state.isInt32() && state.asInt32() != static_cast<int32_t>(JSGenerator::State::Completed);
    };
    if (auto* generator = dynamicDowncast<JSAsyncFunctionGenerator>(call))
        return unfinished(generator->internalField(JSAsyncFunctionGenerator::Field::State).get());
    if (auto* generator = dynamicDowncast<JSAsyncGenerator>(call))
        return unfinished(generator->internalField(static_cast<uint32_t>(JSAsyncGenerator::Field::State)).get());
    if (auto* generator = dynamicDowncast<JSGenerator>(call))
        return unfinished(generator->internalField(JSGenerator::Field::State).get());
    if (auto* record = dynamicDowncast<AbstractModuleRecord>(call))
        return unfinished(record->internalField(AbstractModuleRecord::Field::State).get());
    return false;
}

JSValue variableOf(VM& vm, JSScope* scope, ScopeOffset offset)
{
    if (auto* environment = dynamicDowncast<JSModuleEnvironment>(scope))
        return environment->readVariable(vm, offset);
    if (auto* environment = dynamicDowncast<JSLexicalEnvironment>(scope))
        return environment->variableAt(offset).get();
    if (auto* environment = dynamicDowncast<JSGlobalLexicalEnvironment>(scope))
        return environment->variableAt(offset).get();
    return { };
}

class RjsDebugger final : public JSC::Debugger, public JSC::Debugger::Observer, public JSC::Debugger::Client {
public:
    RjsDebugger(VM& vm, void* data, const Hooks& hooks)
        : JSC::Debugger(vm)
        , m_data(data)
        , m_hooks(hooks)
        , m_next(debuggersOfThread)
    {
        debuggersOfThread = this;
        debuggerCount.fetch_add(1, std::memory_order_acq_rel);
        setClient(this);
        addObserver(*this);
    }

    ~RjsDebugger() final
    {
        RjsDebugger** link = &debuggersOfThread;
        while (*link && *link != this)
            link = &(*link)->m_next;
        if (*link)
            *link = m_next;
        debuggerCount.fetch_sub(1, std::memory_order_acq_rel);
    }

    static RjsDebugger* of(VM& vm)
    {
        if (!debuggerCount.load(std::memory_order_relaxed)) [[likely]]
            return nullptr;
        for (auto* debugger = debuggersOfThread; debugger; debugger = debugger->m_next) {
            if (&debugger->vm() == &vm)
                return debugger;
        }
        return nullptr;
    }

    VM& vm() const { return const_cast<RjsDebugger*>(this)->JSC::Debugger::vm(); }
    RjsDebugger* next() const { return m_next; }
    bool isClosed() const { return m_closed; }
    bool isIdle() const { return !isPaused() && !m_inHook; }

    int32_t add(JSGlobalObject* global)
    {
        if (global->debugger())
            return Status::Occupied;
        attach(global);
        addModules(global);
        return Status::Ok;
    }

    void remove(JSGlobalObject* global)
    {
        if (global->debugger() != this)
            return;
        detach(global, TerminatingDebuggingSession);
        // Code compiled for a debugger does not stop for the next one.
        if (breakpointsActive())
            recompileAllJSFunctions();
    }

    // Breakpoints go off before the last global does: detached while they are active, the code
    // compiled with their hooks stays, and no breakpoint of a later debugger stops in it.
    void close()
    {
        if (m_closed)
            return;
        m_closed = true;
        clearBreakpoints();
        m_bound.clear();
        setPauseOnAllExceptionsBreakpoint(nullptr);
        setPauseOnUncaughtExceptionsBreakpoint(nullptr);
        setPauseOnDebuggerStatementsBreakpoint(nullptr);
        endStep();
        continueProgram();
        if (breakpointsActive())
            deactivate();
        Vector<JSGlobalObject*> globals;
        for (auto* global : this->*reveal(Attached {}))
            globals.append(global);
        for (auto* global : globals)
            detach(global, TerminatingDebuggingSession);
        m_scripts.clear();
    }

    // -- when to be active --------------------------------------------------------------------

    void setModes(uint32_t modes)
    {
        m_modes = modes;
        bool suppressed = modes & Mode::Suppressed;
        auto breakpoint = [&](uint32_t mode) -> RefPtr<Breakpoint> {
            if (suppressed || !(modes & mode))
                return nullptr;
            return Breakpoint::create(specialBreakpoint);
        };
        setPauseOnAllExceptionsBreakpoint(breakpoint(Mode::AllExceptions));
        setPauseOnUncaughtExceptionsBreakpoint(breakpoint(Mode::UncaughtExceptions));
        setPauseOnDebuggerStatementsBreakpoint(breakpoint(Mode::Statements));
        setSuppressAllPauses(suppressed);
        settle();
    }

    void requestPause()
    {
        if (m_closed || m_inPause)
            return;
        m_requested = true;
        settle();
        schedulePauseAtNextOpportunity();
    }

    void cancelRequest()
    {
        m_wanted.store(false, std::memory_order_release);
        if (!std::exchange(m_requested, false))
            return;
        cancelPauseAtNextOpportunity();
        settle();
    }

    void post(bool pause)
    {
        (pause ? m_wanted : m_stop).store(true, std::memory_order_release);
        if (trapInstalled)
            vm().notifyNeedShellTimeoutCheck();
    }

    void trapped()
    {
        // JSC counts as paused while it evaluates a condition or a logpoint, too.
        if (!m_inPause)
            takeRequest();
        bool stop = m_stop.exchange(false, std::memory_order_acq_rel);
        if (!isPaused() || (m_inPause && !m_running))
            return;
        // The pause defers termination for everything run inside it, so what it evaluates is
        // stopped here. An agent's own termination still follows when the pause is over.
        if (stop || vm().hasPendingTermination()) {
            m_stopping = m_running;
            throwStop();
        }
    }

    // A host function may have dropped the exception of the script it called.
    void stopAgain()
    {
        if (m_stopping && vm().isEntered())
            throwStop();
    }

    void atRest()
    {
        if (vm().isEntered())
            return;
        takeRequest();
        rest();
    }

    // -- breakpoints ----------------------------------------------------------------------------

    int32_t bind(BreakpointID id, SourceID source, unsigned line, unsigned column, WTF::String&& condition, WTF::String&& log, uint32_t* at)
    {
        RefPtr provider = m_scripts.get(source);
        if (!provider)
            return Status::Unknown;
        Breakpoint::ActionsVector actions;
        bool logs = !log.isNull();
        if (logs) {
            Breakpoint::Action action(Breakpoint::Action::Type::Probe);
            action.data = WTF::move(log);
            action.id = static_cast<BreakpointActionID>(id);
            actions.append(WTF::move(action));
        }
        auto breakpoint = Breakpoint::create(id, condition, WTF::move(actions), logs);
        breakpoint->link(source, line, column);
        if (!resolveBreakpoint(breakpoint.get(), provider.get()))
            return Status::NoPlace;
        at[0] = breakpoint->lineNumber();
        at[1] = breakpoint->columnNumber();
        if (!setBreakpoint(breakpoint.get()))
            return Status::Occupied;
        m_bound.add(id, WTF::move(breakpoint));
        return Status::Ok;
    }

    void unbind(BreakpointID id)
    {
        if (RefPtr breakpoint = m_bound.take(id))
            removeBreakpoint(*breakpoint);
    }

    int32_t places(SourceID source, int startLine, int startColumn, int endLine, int endColumn, void* out, void (*add)(void*, uint32_t, uint32_t))
    {
        RefPtr provider = m_scripts.get(source);
        if (!provider)
            return Status::Unknown;
        forEachBreakpointLocation(source, provider.get(), startLine, startColumn, endLine, endColumn, [&](int line, int column) {
            add(out, line, column);
        });
        return Status::Ok;
    }

    bool source(SourceID source, void* out, void (*take)(void*, const Text*))
    {
        RefPtr provider = m_scripts.get(source);
        if (!provider)
            return false;
        Text whole = text(provider->source());
        take(out, &whole);
        return true;
    }

    bool breakHere()
    {
        if (m_closed || (m_modes & Mode::Suppressed) || !canBreakProgram())
            return false;
        SetForScope here(m_breakingHere, true);
        uint64_t before = m_pauseNumber;
        breakProgram(Breakpoint::create(specialBreakpoint));
        return m_pauseNumber != before;
    }

    // -- while paused ---------------------------------------------------------------------------

    uint64_t pauseNumber() const { return m_inPause ? m_pauseNumber : 0; }
    bool isAt(uint64_t pause) const { return m_inPause && !m_closed && pause == m_pauseNumber; }

    uint32_t hold(JSValue value)
    {
        m_held.append(Strong<JSC::Unknown>(vm(), value ? value : jsUndefined()));
        return m_held.size();
    }

    bool held(uint32_t handle, JSValue& value) const
    {
        if (!handle || handle > m_held.size())
            return false;
        value = m_held[handle - 1].get();
        return true;
    }

    DebuggerCallFrame* frameAt(uint32_t index)
    {
        makeFrames();
        return index < m_frames.size() ? m_frames[index].get() : nullptr;
    }

    uint32_t frames(uint32_t from, uint32_t limit, void* out, void (*add)(void*, const FrameInfo*))
    {
        makeFrames();
        for (size_t i = from; i < m_frames.size() && i - from < limit; ++i) {
            auto& frame = *m_frames[i];
            auto name = frame.functionName(vm());
            FrameInfo info { static_cast<uint32_t>(i), knownScript(frame.sourceID()), frame.line(), frame.column(), text(name), text(StringView()) };
            add(out, &info);
        }
        return m_frames.size();
    }

    void asyncFrames(uint32_t limit, void* out, void (*add)(void*, const FrameInfo*))
    {
        if (!Options::useAsyncStackTrace() || !vm().topCallFrame)
            return;
        DeferGC keep(vm());
        Vector<StackFrame> found;
        auto test = [](const StackFrame& frame) { return frame.isAsyncFrame(); };
        ScopedLambda<bool(const StackFrame&)> isAsync = test;
        vm().interpreter.getStackTrace(m_pausedIn, found, 0, limit, nullptr, nullptr, nullptr, &isAsync);
        uint32_t index = 0;
        for (auto& frame : found) {
            if (!frame.isAsyncFrame())
                continue;
            auto name = frame.functionName(vm());
            auto url = frame.sourceURL(vm(), AllowURLOverride::Yes);
            FrameInfo info { index++, 0, -1, -1, text(name), text(url) };
            if (!frame.isCompiledFrame())
                info.script = knownScript(frame.sourceID());
            if (frame.hasLineAndColumnInfo()) {
                auto at = frame.computeLineAndColumn();
                info.line = static_cast<int32_t>(at.line) - 1;
                info.column = static_cast<int32_t>(at.column) - 1;
            }
            add(out, &info);
        }
    }

    int32_t thisOf(uint32_t frame, void* out, void (*take)(void*, const Preview*))
    {
        auto* at = frameAt(frame);
        if (!at)
            return Status::BadArg;
        give(at->thisValue(vm()), out, take);
        return Status::Ok;
    }

    Vector<JSScope*> scopeChain(uint32_t frame)
    {
        Vector<JSScope*> chain;
        if (auto* at = frameAt(frame)) {
            for (JSScope* scope = (at->scope(vm())->*reveal(ScopeOf {})).get(); scope; scope = scope->next())
                chain.append(scope);
        }
        return chain;
    }

    int32_t scopes(uint32_t frame, void* out, void (*add)(void*, const ScopeInfo*))
    {
        auto* at = frameAt(frame);
        if (!at)
            return Status::BadArg;
        auto chain = scopeChain(frame);
        size_t locals = localScopes(*at, chain);
        for (size_t i = 0; i < chain.size(); ++i) {
            JSScope* scope = chain[i];
            ScopeInfo info { };
            info.kind = kindOf(scope);
            info.isLocal = i < locals;
            info.line = info.column = -1;
            if (info.kind == ScopeKind::With)
                info.object = hold(uncheckedDowncast<JSWithScope>(scope)->object());
            else if (info.kind == ScopeKind::Global)
                info.object = hold(scope->realm()->globalThis());
            WTF::String name;
            if (SymbolTable* table = info.object ? nullptr : scope->symbolTable()) {
                name = table->inferredName();
                auto where = table->debuggerLocation();
                if (where.sourceID != noSourceID) {
                    info.script = knownScript(where.sourceID);
                    info.line = static_cast<int32_t>(where.line) - 1;
                    info.column = static_cast<int32_t>(where.column) - 1;
                }
            }
            info.name = text(name);
            add(out, &info);
        }
        return Status::Ok;
    }

    int32_t variables(uint32_t frame, uint32_t index, uint32_t limit, uint32_t* total, void* out, void (*add)(void*, const VariableInfo*))
    {
        auto chain = scopeChain(frame);
        if (index >= chain.size() || !hasVariables(chain[index]))
            return Status::BadArg;
        JSScope* scope = chain[index];
        struct Slot {
            WTF::String name;
            ScopeOffset offset;
            bool isReadOnly;
        };
        Vector<Slot> slots;
        if (SymbolTable* table = scope->symbolTable()) {
            ConcurrentJSLocker locker(table->m_lock);
            for (auto it = table->begin(locker), end = table->end(locker); it != end; ++it) {
                if (!it->key->isSymbol() && it->value.varOffset().isScope())
                    slots.append({ WTF::String(it->key.get()), it->value.scopeOffset(), it->value.isReadOnly() });
            }
        }
        std::sort(slots.begin(), slots.end(), [](const Slot& a, const Slot& b) { return a.offset.offset() < b.offset.offset(); });
        Vector<Identifier> imports = importsOf(scope);
        *total = slots.size() + imports.size();
        uint32_t given = 0;
        auto send = [&](const WTF::String& name, bool isReadOnly, JSValue value) {
            Described described;
            describe(value ? value : jsUndefined(), described);
            VariableInfo info { text(name), isReadOnly, !!value, described.out };
            add(out, &info);
            ++given;
        };
        for (auto& slot : slots) {
            if (given == limit)
                return Status::Ok;
            send(slot.name, slot.isReadOnly, variableOf(vm(), scope, slot.offset));
        }
        for (auto& name : imports) {
            if (given == limit)
                return Status::Ok;
            send(name.string(), true, inquire(scope, name));
        }
        return Status::Ok;
    }

    int32_t setVariable(uint32_t frame, uint32_t index, WTF::String&& name, uint32_t handle, uint64_t* error)
    {
        JSValue value;
        auto chain = scopeChain(frame);
        if (index >= chain.size() || !held(handle, value))
            return Status::BadArg;
        if (vm().executionForbidden() || vm().hasPendingTermination())
            return Status::Stopped;
        Run run(*this);
        JSScope* scope = chain[index];
        JSObject* target = scope;
        auto identifier = Identifier::fromString(vm(), name);
        auto catchScope = DECLARE_TOP_EXCEPTION_SCOPE(vm());
        if (hasVariables(scope)) {
            for (auto& import : importsOf(scope)) {
                if (import == identifier)
                    return Status::ReadOnly;
            }
            SymbolTable* table = scope->symbolTable();
            if (!table)
                return Status::Unknown;
            ScopeOffset offset;
            {
                ConcurrentJSLocker locker(table->m_lock);
                auto found = table->find(locker, identifier.impl());
                if (found == table->end(locker) || !found->value.varOffset().isScope())
                    return Status::Unknown;
                if (found->value.isReadOnly())
                    return Status::ReadOnly;
                offset = found->value.scopeOffset();
            }
            if (!variableOf(vm(), scope, offset))
                return Status::Uninitialized;
        } else {
            target = JSScope::objectAtScope(scope);
            bool exists = target->hasProperty(m_pausedIn, identifier);
            bool threw = takeError(catchScope, error);
            if (m_stopping)
                return Status::Stopped;
            if (threw)
                return Status::Threw;
            if (!exists)
                return Status::Unknown;
        }
        PutPropertySlot slot(target, true);
        target->methodTable()->put(target, scope->realm(), identifier, value, slot);
        bool threw = takeError(catchScope, error);
        if (m_stopping)
            return Status::Stopped;
        return threw ? Status::Threw : Status::Ok;
    }

    int32_t evaluate(uint32_t frame, const WTF::String& code, uint32_t* threw, void* out, void (*take)(void*, const Preview*))
    {
        auto* at = frameAt(frame);
        if (!at)
            return Status::BadArg;
        if (vm().executionForbidden() || vm().hasPendingTermination())
            return Status::Stopped;
        Run run(*this);
        NakedPtr<Exception> exception;
        JSValue result = at->evaluateWithScopeExtension(vm(), code, nullptr, exception);
        if (m_closed)
            return Status::Stale;
        if (m_stopping || (exception && vm().isTerminationException(exception.get())))
            return Status::Stopped;
        *threw = !!exception;
        give(exception ? exception->value() : result, out, take);
        return Status::Ok;
    }

    bool exceptionHere(void* out, void (*take)(void*, const Preview*))
    {
        if (!m_exception)
            return false;
        give(m_exception.get(), out, take);
        return true;
    }

    int32_t properties(uint32_t handle, uint32_t limit, uint32_t* total, void* out, void (*add)(void*, const PropertyInfo*), void (*prototype)(void*, const Preview*))
    {
        JSValue value;
        if (!held(handle, value) || !value.isObject())
            return Status::BadArg;
        JSObject* object = asObject(value);
        uint32_t given = 0;
        *total = 0;
        auto send = [&](const WTF::String& name, uint32_t flags, JSValue data, JSValue getter = { }, JSValue setter = { }) {
            ++*total;
            if (given == limit)
                return;
            ++given;
            Described described;
            describe(data ? data : jsUndefined(), described);
            PropertyInfo info { text(name), flags, getter ? hold(getter) : 0, setter ? hold(setter) : 0, 0, described.out };
            add(out, &info);
        };
        if (auto* proxy = dynamicDowncast<ProxyObject>(object)) {
            if (!proxy->isRevoked()) {
                send("[[Target]]"_s, Flag::Internal, proxy->target());
                send("[[Handler]]"_s, Flag::Internal, proxy->handler());
            }
            return Status::Ok;
        }

        // Elements by index first: listing the names would make a string for each of them.
        uint32_t elements = 0;
        if (auto* array = dynamicDowncast<JSArray>(object))
            elements = array->length();
        else if (auto* view = dynamicDowncast<JSArrayBufferView>(object); view && view->type() != DataViewType)
            elements = std::min<size_t>(view->length(), UINT32_MAX);
        auto sendElement = [&](uint32_t i) {
            if (auto found = inquireSlot(object, Identifier::from(vm(), i)))
                send(WTF::String::number(i), found->flags, found->value, found->getter, found->setter);
        };
        if (auto* array = dynamicDowncast<JSArray>(object)) {
            uint32_t present = 0;
            for (uint32_t i = 0, end = std::min(elements, array->getVectorLength()); i < end; ++i) {
                if (!array->canGetIndexQuickly(i))
                    continue;
                ++present;
                if (given < limit)
                    sendElement(i);
            }
            Vector<uint32_t> sparse = sparseIndices(array);
            present += sparse.size();
            for (uint32_t i : sparse) {
                if (given == limit)
                    break;
                sendElement(i);
            }
            *total = present;
        } else {
            for (uint32_t i = 0; i < elements && given < limit; ++i)
                sendElement(i);
            *total = elements;
        }

        PropertyNameArrayBuilder names(vm(), PropertyNameMode::StringsAndSymbols, PrivateSymbolMode::Exclude);
        {
            auto catchScope = DECLARE_TOP_EXCEPTION_SCOPE(vm());
            if (elements)
                object->getOwnNonIndexPropertyNames(m_pausedIn, names, DontEnumPropertiesMode::Include);
            else
                object->methodTable()->getOwnPropertyNames(object, m_pausedIn, names, DontEnumPropertiesMode::Include);
            if (takeError(catchScope, nullptr))
                return Status::Ok;
        }
        for (const auto& name : names) {
            if (given >= limit) {
                ++*total;
                continue;
            }
            auto found = inquireSlot(object, name);
            if (!found)
                continue;
            bool isSymbol = name.isSymbol();
            send(isSymbol ? WTF::String(static_cast<SymbolImpl*>(name.impl())) : name.string(), found->flags | (isSymbol ? Flag::IsSymbol : 0), found->value, found->getter, found->setter);
        }
        if (!object->structure()->typeInfo().overridesGetPrototype())
            give(object->getPrototypeDirect(), out, prototype);
        return Status::Ok;
    }

    void preview(JSValue value, void* out, void (*take)(void*, const Preview*)) { give(value, out, take); }

private:
    template<typename Call>
    auto inHook(Call&& call)
    {
        ++m_inHook;
        auto leave = makeScopeExit([&] { --m_inHook; });
        return call();
    }

    // Script that runs for the paused program, which a stop is for.
    class Run {
    public:
        explicit Run(RjsDebugger& debugger)
            : m_debugger(debugger)
        {
            if (!m_debugger.m_running++)
                m_debugger.m_stop.store(false, std::memory_order_release);
        }
        ~Run()
        {
            if (!--m_debugger.m_running)
                m_debugger.m_stopping = false;
        }

    private:
        RjsDebugger& m_debugger;
    };

    void throwStop()
    {
        Exception* termination = vm().ensureTerminationException();
        // This also forbids an agent to run any script again.
        if (vm().hasPendingTermination()) {
            vm().throwTerminationException();
            return;
        }
        auto scope = DECLARE_THROW_SCOPE(vm());
        scope.throwException(vm().entryScope->globalObject(), termination);
    }

    struct Found {
        uint32_t flags;
        JSValue value;
        JSValue getter;
        JSValue setter;
    };

    // -- JSC::Debugger ----------------------------------------------------------------------------

    void handlePause(JSGlobalObject* global) final
    {
        if (m_closed || vm().hasPendingTermination()) {
            continueProgram();
            return;
        }
        uint32_t reason = Reason::Step;
        if (pausingBreakpointID() != noBreakpointID)
            reason = Reason::AtBreakpoint;
        else if (reasonForPause() == PausedForException) {
            reason = Reason::AtException;
            m_exception.set(vm(), currentException());
        } else if (reasonForPause() == PausedForDebuggerStatement)
            reason = Reason::AtStatement;
        else if (m_breakingHere)
            reason = Reason::Here;
        else if (m_requested)
            reason = Reason::Requested;
        m_requested = false;
        endStep();
        ++m_pauseNumber;
        m_inPause = true;
        m_pausedIn = global;
        ++pausesOnThread;
        uint32_t action = inHook([&] { return m_hooks.paused(m_data, global, m_pauseNumber, reason, pausingBreakpointID()); });
        --pausesOnThread;
        m_inPause = false;
        m_pausedIn = nullptr;
        m_frames.clear();
        m_held.clear();
        m_exception.clear();
        m_wanted.store(false, std::memory_order_release);
        m_stop.store(false, std::memory_order_release);
        if (m_closed || vm().hasPendingTermination())
            action = Action::Continue;
        resume(action);
    }

    // JSC asks this before each place it could stop at, which makes it the one hook a step has
    // there. It never says that another debugger is in the way.
    bool isPauseBlockedByAnotherDebugger() const final
    {
        if (m_stepping && (m_call || m_leaving))
            const_cast<RjsDebugger*>(this)->watchStep();
        return false;
    }

    void reportException(JSGlobalObject* global, Exception* exception) const final
    {
        if (m_closed || vm().isTerminationException(exception))
            return;
        auto* self = const_cast<RjsDebugger*>(this);
        BreakpointID id = m_logging;
        if (id)
            self->m_logThrew = true;
        else
            id = self->breakpointHere();
        self->inHook([&] { m_hooks.failed(m_data, global, id, JSValue::encode(exception->value())); });
    }

    // -- Debugger::Client ---------------------------------------------------------------------------

    void debuggerWillEvaluate(JSC::Debugger&, JSGlobalObject*, const Breakpoint::Action& action) final
    {
        m_logging = action.id;
        m_logThrew = false;
    }

    void debuggerDidEvaluate(JSC::Debugger&, JSGlobalObject*, const Breakpoint::Action&) final { m_logging = noBreakpointID; }

    // -- Debugger::Observer ---------------------------------------------------------------------------

    void didParseSource(JSGlobalObject* global, SourceID id, const JSC::Debugger::Script& script) final
    {
        if (m_closed || script.sourceProvider->sourceType() == SourceProviderSourceType::WebAssembly)
            return;
        // What a condition or an evaluation is made of.
        if (isPaused() && script.url.isEmpty() && script.sourceURL.isEmpty())
            return;
        dropScripts();
        m_scripts.set(id, script.sourceProvider);
        ScriptInfo info { id, script.sourceProvider->sourceType() == SourceProviderSourceType::Module,
            script.startLine, script.startColumn, script.endLine, script.endColumn,
            text(script.url), text(script.sourceURL), text(script.sourceMappingURL) };
        SetForScope parsing(m_parsing, true);
        inHook([&] { m_hooks.parsed(m_data, global, &info); });
    }

    void willEnter(CallFrame* frame) final
    {
        // A frame just entered is not the one a step waits for, even at its address.
        if (this->*reveal(PauseOnFrame {}) == frame && !(m_call && suspendedCallOf(frame) == m_call.get()))
            this->*reveal(PauseOnFrame {}) = nullptr;
    }

    void breakpointActionProbe(JSGlobalObject* global, BreakpointActionID id, unsigned, unsigned, JSValue value) final
    {
        if (!m_closed && !m_logThrew)
            inHook([&] { m_hooks.logged(m_data, global, id, JSValue::encode(value)); });
    }

    // Optimized code leaves its loops only at a call, so a loop without one would neither pause nor
    // stop at a breakpoint set during it: while the debugger is active, functions with loops stay in
    // the baseline tier.
    void applyBreakpoints(CodeBlock* codeBlock) final
    {
        auto* executable = codeBlock->ownerExecutable();
        if (m_closed || !breakpointsActive() || executable->neverOptimize())
            return;
        for (const auto& instruction : codeBlock->instructions()) {
            if (instruction->opcodeID() != op_loop_hint)
                continue;
            executable->setNeverOptimize(true);
            if (m_unoptimized.size() >= m_sweepAt) {
                m_unoptimized.removeAllMatching([](auto& known) { return !known; });
                m_sweepAt = std::max<size_t>(1024, m_unoptimized.size() * 2);
            }
            m_unoptimized.append(Weak<ScriptExecutable>(executable));
            return;
        }
    }

    // The program ended, or a condition was false, before the pause that was asked for.
    void didDropPauseAtNextOpportunity() final
    {
        if (m_requested)
            schedulePauseAtNextOpportunity();
    }

    // ---------------------------------------------------------------------------------------------------

    void settle()
    {
        if (m_closed)
            return;
        bool active = (m_modes & (Mode::Wanted | Mode::AllExceptions | Mode::UncaughtExceptions | Mode::Statements)) || m_requested || m_stepping;
        if (active == breakpointsActive())
            return;
        // Switching throws all compiled code away, at once when no script runs; not while the
        // parser that reports a script is still at work on it.
        if (m_parsing && !vm().isEntered())
            return;
        if (active)
            activateBreakpoints();
        else
            deactivate();
    }

    void deactivate()
    {
        for (auto& executable : m_unoptimized) {
            if (executable)
                executable->setNeverOptimize(false);
        }
        m_unoptimized.clear();
        deactivateBreakpoints();
    }

    void takeRequest()
    {
        if (m_wanted.exchange(false, std::memory_order_acq_rel))
            requestPause();
    }

    void endStep()
    {
        m_stepping = false;
        m_leaving = nullptr;
        m_call.clear();
    }

    void resume(uint32_t action)
    {
        CallFrame* frame = this->*reveal(CurrentFrame {});
        if (action == Action::Continue || !frame || frame->isEmptyTopLevelCallFrameForDebugger()) {
            continueProgram();
            settle();
            return;
        }
        m_stepping = true;
        settle();
        if (action == Action::Into)
            stepIntoStatement();
        else {
            EntryFrame* entry = vm().topEntryFrame;
            // Stopped inside a host function: its caller is what the person looks at.
            if (!codeBlockOf(frame)) {
                stepOutOfFunction();
                EntryFrame* callerEntry = entry;
                CallFrame* caller = frame->callerFrameUnlessCompiled(vm(), callerEntry);
                if (action == Action::Out && caller) {
                    frame = caller;
                    entry = callerEntry;
                    this->*reveal(PauseOnFrame {}) = caller->callerFrameUnlessCompiled(vm(), callerEntry);
                }
            } else if (action == Action::Out)
                stepOutOfFunction();
            else {
                stepOverStatement();
                if (JSObject* call = suspendedCallOf(frame))
                    m_call = Weak<JSObject>(call);
            }
            // The compiled caller of a source function has no place to stop at: the step ends at
            // the first source code that runs once this frame is gone.
            if (AOT::isCallerCompiled(vm(), frame, entry)) {
                m_leaving = frame;
                m_leavingCallee = frame->callee().rawPtr();
                // JSC stops stepping right after a pause that leaves it no frame to wait for, and
                // only ever compares this one.
                if (auto& target = this->*reveal(PauseOnFrame {}); !target)
                    target = reinterpret_cast<CallFrame*>(this);
            }
        }
        vm().whenIdle([vm = &vm()] {
            if (auto* debugger = of(*vm))
                debugger->leftStack();
        });
    }

    void watchStep()
    {
        switch (reasonForPause()) {
        case PausedAtStatement:
        case PausedAtExpression:
        case PausedBeforeReturn:
        case PausedAtEndOfProgram:
            break;
        default:
            return;
        }
        CallFrame* now = this->*reveal(CurrentFrame {});
        bool arrived = m_call && suspendedCallOf(now) == m_call.get();
        if (!arrived && m_leaving) {
            bool running = false;
            StackVisitor::visit(vm().topCallFrame, vm(), [&](StackVisitor& visitor) {
                running = visitor->callFrame() == m_leaving && visitor->callee().rawPtr() == m_leavingCallee;
                return running ? IterationStatus::Done : IterationStatus::Continue;
            });
            arrived = !running;
        }
        if (arrived)
            this->*reveal(PauseOnFrame {}) = now;
    }

    void leftStack()
    {
        m_leaving = nullptr;
        this->*reveal(PauseOnFrame {}) = nullptr;
        rest();
    }

    void rest()
    {
        if (m_closed || isPaused())
            return;
        if (m_stepping) {
            JSObject* call = m_call.get();
            if (isPauseAtNextOpportunityScheduled() || (call && mayResume(call)))
                return;
            endStep();
        }
        if (isStepping() && !m_requested)
            leaveSteppingMode(reveal(SetSteppingMode {}));
        settle();
    }

    template<typename SteppingMode>
    void leaveSteppingMode(void (JSC::Debugger::*set)(SteppingMode))
    {
        (static_cast<JSC::Debugger*>(this)->*set)(static_cast<SteppingMode>(0));
    }

    // `attach` finds scripts by their functions, and JSC makes those a module declares only when
    // something reads them.
    void addModules(JSGlobalObject* global)
    {
        Vector<Ref<SourceProvider>> found;
        {
            HeapIterationScope iteration(vm().heap);
            vm().heap.objectSpace().forEachLiveCell(iteration, [&](HeapCell* cell, HeapCell::Kind kind) {
                if (!isJSCellKind(kind))
                    return IterationStatus::Continue;
                auto* module = dynamicDowncast<JSModuleRecord>(static_cast<JSCell*>(cell));
                if (!module || module->realm() != global)
                    return IterationStatus::Continue;
                auto* provider = module->sourceCode().provider();
                if (provider && !m_scripts.contains(provider->asID()))
                    found.append(*provider);
                return IterationStatus::Continue;
            });
        }
        for (auto& provider : found)
            sourceParsed(global, provider.ptr(), -1, WTF::String());
    }

    BreakpointID breakpointHere()
    {
        auto& frame = currentDebuggerCallFrame();
        BreakpointID onLine = noBreakpointID;
        for (auto& [id, breakpoint] : m_bound) {
            if (breakpoint->sourceID() != frame.sourceID() || static_cast<int>(breakpoint->lineNumber()) != frame.line())
                continue;
            if (static_cast<int>(breakpoint->columnNumber()) == frame.column())
                return id;
            if (!breakpoint->columnNumber())
                onLine = id;
        }
        return onLine;
    }

    uint32_t knownScript(SourceID id) const { return id != noSourceID && m_scripts.contains(id) ? id : 0; }

    // Lets go of scripts that nothing but the debugger still holds and nobody can name: those
    // without a URL and those a later script with the same URL replaced.
    void dropScripts()
    {
        if (m_scripts.size() < m_dropAt)
            return;
        HashMap<WTF::String, SourceID> newest;
        for (auto& [id, provider] : m_scripts) {
            if (!provider->sourceURL().isEmpty()) {
                auto& last = newest.add(provider->sourceURL(), id).iterator->value;
                last = std::max(last, id);
            }
        }
        Vector<SourceID> dropped;
        for (auto& [id, provider] : m_scripts) {
            const auto& url = provider->sourceURL();
            bool isNamed = !provider->sourceURLDirective().isEmpty() || (!url.isEmpty() && newest.get(url) == id);
            if (!isNamed && provider->hasOneRef())
                dropped.append(id);
        }
        for (auto id : dropped) {
            m_scripts.remove(id);
            inHook([&] { m_hooks.dropped(m_data, id); });
        }
        m_dropAt = std::max<size_t>(256, m_scripts.size() * 2);
    }

    void makeFrames()
    {
        if (!m_frames.isEmpty())
            return;
        bool inAsyncBody = false;
        for (RefPtr frame = &currentDebuggerCallFrame(); frame; frame = frame->callerFrame()) {
            if (frame->isTailDeleted())
                inAsyncBody = false;
            else {
                auto* codeBlock = codeBlockOf(frame.get()->*reveal(MachineFrame {}));
                if (!codeBlock)
                    continue;
                auto* function = dynamicDowncast<FunctionExecutable>(codeBlock->ownerExecutable());
                if (function && function->isBuiltinFunction())
                    continue;
                // Up to its first await, an async function's body runs in a call of its own inside that of the function.
                auto mode = codeBlock->unlinkedCodeBlock()->parseMode();
                bool isBody = isAsyncFunctionBodyParseMode(mode) && mode != SourceParseMode::AsyncGeneratorBodyMode;
                if (std::exchange(inAsyncBody, isBody) && isAsyncFunctionWrapperParseMode(mode))
                    continue;
            }
            m_frames.append(frame);
        }
    }

    // How many scopes at the front of the chain belong to the frame's own function.
    size_t localScopes(DebuggerCallFrame& frame, const Vector<JSScope*>& chain)
    {
        if (frame.isTailDeleted())
            return 0;
        CallFrame* machine = frame.*reveal(MachineFrame {});
        auto* callee = dynamicDowncast<JSCallee>(machine->jsCallee());
        if (!callee)
            return 0;
        size_t count = 0;
        while (count < chain.size() && chain[count] != callee->scope())
            ++count;
        if (count == chain.size())
            return 0;
        // The body of an async function or a generator is a function inside the one that was
        // written, whose scopes hold the parameters.
        auto* codeBlock = codeBlockOf(machine);
        if (codeBlock && isGeneratorOrAsyncFunctionBodyParseMode(codeBlock->unlinkedCodeBlock()->parseMode())) {
            for (; count < chain.size() && kindOf(chain[count]) == ScopeKind::Closure; ++count) {
                SymbolTable* table = chain[count]->symbolTable();
                if (table && table->size())
                    return count + 1;
            }
        }
        return count;
    }

    static uint32_t kindOf(JSScope* scope)
    {
        if (scope->isGlobalObject())
            return ScopeKind::Global;
        if (scope->isGlobalLexicalEnvironment())
            return ScopeKind::Script;
        if (scope->isWithScope())
            return ScopeKind::With;
        if (scope->isModuleScope())
            return ScopeKind::Module;
        if (scope->isCatchScope())
            return ScopeKind::Catch;
        if (scope->isFunctionNameScopeObject())
            return ScopeKind::FunctionName;
        return scope->isNestedLexicalScope() ? ScopeKind::Block : ScopeKind::Closure;
    }

    static bool hasVariables(JSScope* scope)
    {
        auto kind = kindOf(scope);
        return kind != ScopeKind::Global && kind != ScopeKind::With;
    }

    static Vector<Identifier> importsOf(JSScope* scope)
    {
        Vector<Identifier> names;
        if (auto* environment = dynamicDowncast<JSModuleEnvironment>(scope)) {
            for (const auto& entry : environment->moduleRecord()->importEntries().values())
                names.append(entry.localName);
        }
        return names;
    }

    // An own property as it is, with no getter, trap or other script run.
    std::optional<Found> inquireSlot(JSObject* object, const Identifier& name)
    {
        auto catchScope = DECLARE_TOP_EXCEPTION_SCOPE(vm());
        PropertySlot slot(object, PropertySlot::InternalMethodType::VMInquiry, &vm());
        bool exists = object->methodTable()->getOwnPropertySlot(object, m_pausedIn, name, slot);
        slot.disallowVMEntry.reset();
        if (takeError(catchScope, nullptr) || !exists)
            return std::nullopt;
        Found found { };
        unsigned attributes = slot.attributes();
        if (!(attributes & PropertyAttribute::DontEnum))
            found.flags |= Flag::Enumerable;
        if (!(attributes & PropertyAttribute::ReadOnly) && !slot.isAccessor())
            found.flags |= Flag::Writable;
        if (!(attributes & PropertyAttribute::DontDelete))
            found.flags |= Flag::Configurable;
        if (slot.isAccessor()) {
            found.flags |= Flag::Accessor;
            auto* pair = slot.getterSetter();
            if (!pair->isGetterNull())
                found.getter = pair->getter();
            if (!pair->isSetterNull())
                found.setter = pair->setter();
        } else if (slot.isValue()) {
            found.value = slot.getValue(m_pausedIn, name);
            if (takeError(catchScope, nullptr))
                return std::nullopt;
        } else
            found.flags |= Flag::Native;
        return found;
    }

    // The elements an array keeps outside its vector, in order.
    static Vector<uint32_t> sparseIndices(JSArray* array)
    {
        Vector<uint32_t> indices;
        if (!hasAnyArrayStorage(array->indexingType()))
            return indices;
        if (SparseArrayValueMap* map = array->butterfly()->arrayStorage()->m_sparseMap.get()) {
            for (auto it = map->begin(), end = map->end(); it != end; ++it)
                indices.append(it->index());
        }
        std::sort(indices.begin(), indices.end());
        return indices;
    }

    JSValue inquire(JSObject* object, const Identifier& name)
    {
        auto found = inquireSlot(object, name);
        return found ? found->value : JSValue();
    }

    static bool takeError(TopExceptionScope& scope, uint64_t* error)
    {
        Exception* exception = scope.exception();
        if (!exception)
            return false;
        if (error)
            *error = JSValue::encode(exception->value());
        scope.clearException();
        return true;
    }

    void give(JSValue value, void* out, void (*take)(void*, const Preview*))
    {
        Described described;
        describe(value ? value : jsUndefined(), described);
        take(out, &described.out);
    }

    void describe(JSValue value, Described& into)
    {
        auto& out = into.out;
        out = { };
        out.handle = hold(value);
        if (value.isUndefined())
            out.kind = Kind::Undefined;
        else if (value.isNull())
            out.kind = Kind::Null;
        else if (value.isBoolean()) {
            out.kind = Kind::Boolean;
            into.text = value.isTrue() ? "true"_s : "false"_s;
        } else if (value.isNumber()) {
            out.kind = Kind::Number;
            double number = value.asNumber();
            into.text = !number && std::signbit(number) ? "-0"_s : WTF::String::number(number);
        } else if (value.isString()) {
            out.kind = Kind::String;
            out.size = asString(value)->length();
            into.text = textOf(asString(value));
        } else if (value.isSymbol()) {
            out.kind = Kind::Symbol;
            into.text = asSymbol(value)->tryGetDescriptiveString().value_or(WTF::String());
        } else if (value.isBigInt()) {
            out.kind = Kind::BigInt;
            auto* big = value.isHeapBigInt() ? value.asHeapBigInt() : nullptr;
            if (big && big->length() <= longestBigInt)
                into.text = JSBigInt::tryGetString(vm(), big, 10).left(longestText);
        } else if (value.isObject())
            describeObject(asObject(value), into);
        out.className = text(into.className);
        out.text = text(into.text);
    }

    void describeObject(JSObject* object, Described& into)
    {
        auto& out = into.out;
        if (dynamicDowncast<ProxyObject>(object)) {
            out.kind = object->isCallable() ? Kind::Function : Kind::Object;
            into.className = "Proxy"_s;
            return;
        }
        out.kind = object->isCallable() ? Kind::Function : Kind::Object;
        into.className = JSObject::calculatedClassName(object);
        if (out.kind == Kind::Function)
            into.text = getCalculatedDisplayName(vm(), object).left(longestText);
        else if (auto* array = dynamicDowncast<JSArray>(object))
            out.size = array->length();
        else if (auto* view = dynamicDowncast<JSArrayBufferView>(object))
            out.size = view->length();
        else if (object->isErrorInstance()) {
            JSValue message = inquire(object, vm().propertyNames->message);
            if (message && message.isString())
                into.text = textOf(asString(message));
        }
    }

    WTF::String textOf(JSString* string)
    {
        auto catchScope = DECLARE_TOP_EXCEPTION_SCOPE(vm());
        WTF::String whole = string->value(m_pausedIn);
        if (takeError(catchScope, nullptr))
            return { };
        return whole.left(longestText);
    }

    void* m_data;
    Hooks m_hooks;
    RjsDebugger* m_next;
    HashMap<SourceID, RefPtr<SourceProvider>> m_scripts;
    size_t m_dropAt { 256 };
    Vector<Weak<ScriptExecutable>> m_unoptimized;
    size_t m_sweepAt { 1024 };
    HashMap<BreakpointID, RefPtr<Breakpoint>> m_bound;
    std::atomic<bool> m_wanted { false };
    std::atomic<bool> m_stop { false };
    unsigned m_running { 0 };
    bool m_stopping { false };
    uint32_t m_modes { 0 };
    unsigned m_inHook { 0 };
    bool m_closed { false };
    bool m_parsing { false };
    bool m_requested { false };
    bool m_breakingHere { false };

    BreakpointID m_logging { noBreakpointID };
    bool m_logThrew { false };

    bool m_stepping { false };
    // A step over, in a body that may suspend: it also ends where this call goes on.
    Weak<JSObject> m_call;
    CallFrame* m_leaving { nullptr };
    void* m_leavingCallee { nullptr };

    uint64_t m_pauseNumber { 0 };
    bool m_inPause { false };
    JSGlobalObject* m_pausedIn { nullptr };
    Strong<JSC::Unknown> m_exception;
    Vector<RefPtr<DebuggerCallFrame>> m_frames;
    Vector<Strong<JSC::Unknown>> m_held;
};

void onTrap(VM& vm)
{
    if (auto* debugger = RjsDebugger::of(vm))
        debugger->trapped();
}

// JSC's own frames and those of the hooks hold a debugger that is closed under them; it goes at
// the VM's next rest.
void reap(RjsDebugger* debugger)
{
    if (debugger->isClosed() && debugger->isIdle())
        delete debugger;
}

JSGlobalObject* globalOf(void* global) { return static_cast<JSGlobalObject*>(global); }
RjsDebugger* debuggerOf(void* debugger) { return static_cast<RjsDebugger*>(debugger); }

class Locked final {
public:
    explicit Locked(VM& vm)
    {
        if (!vm.apiLock().currentThreadIsHoldingLock())
            m_holder.emplace(vm);
    }

private:
    std::optional<JSLockHolder> m_holder;
};

} // namespace

void rjsDebuggerInstallTrap()
{
    g_jscConfig.shellTimeoutCheckCallback = onTrap;
    trapInstalled = true;
}

bool rjsDebuggerIsPaused(VM& vm)
{
    auto* debugger = RjsDebugger::of(vm);
    return debugger && debugger->isPaused();
}

void rjsDebuggerAtRest(VM& vm)
{
    auto* debugger = RjsDebugger::of(vm);
    if (!debugger)
        return;
    if (debugger->isClosed())
        reap(debugger);
    else
        debugger->atRest();
}

bool rjsDebuggerHoldsThread()
{
    return pausesOnThread;
}

void rjsDebuggerKeepAwaitSteps()
{
    for (auto* debugger = debuggersOfThread; debugger; debugger = debugger->next()) {
        if (auto& timer = static_cast<JSC::Debugger*>(debugger)->*reveal(AwaitTimer {}); timer && timer->isScheduled())
            timer->cancelTimer();
    }
}

void rjsDebuggerInterrupt(VM& vm)
{
    if (trapInstalled && debuggerCount.load(std::memory_order_acquire))
        vm.notifyNeedShellTimeoutCheck();
}

void rjsDebuggerStopAgain(VM& vm)
{
    if (auto* debugger = RjsDebugger::of(vm))
        debugger->stopAgain();
}

void rjsDebuggerForgetVM(VM& vm)
{
    if (auto* debugger = RjsDebugger::of(vm)) {
        debugger->close();
        delete debugger;
    }
}

// Null when the VM already has a debugger.
extern "C" void* rjs_debugger_create(void* global, void* data, const Hooks* hooks)
{
    VM& vm = globalOf(global)->vm();
    Locked lock(vm);
    if (auto* old = RjsDebugger::of(vm)) {
        reap(old);
        if (RjsDebugger::of(vm))
            return nullptr;
    }
    if (globalOf(global)->debugger())
        return nullptr;
    return new RjsDebugger(vm, data, *hooks);
}

extern "C" void rjs_debugger_close(void* debugger)
{
    auto* self = debuggerOf(debugger);
    Locked lock(self->vm());
    self->close();
    reap(self);
}

extern "C" int32_t rjs_debugger_add(void* debugger, void* global)
{
    auto* self = debuggerOf(debugger);
    VM& vm = self->vm();
    if (&globalOf(global)->vm() != &vm)
        return Status::BadArg;
    Locked lock(vm);
    return self->add(globalOf(global));
}

extern "C" void rjs_debugger_remove(void* debugger, void* global)
{
    Locked lock(debuggerOf(debugger)->vm());
    debuggerOf(debugger)->remove(globalOf(global));
}

extern "C" void rjs_debugger_modes(void* debugger, uint32_t modes)
{
    Locked lock(debuggerOf(debugger)->vm());
    debuggerOf(debugger)->setModes(modes);
}

extern "C" void rjs_debugger_pause(void* debugger, int32_t on)
{
    Locked lock(debuggerOf(debugger)->vm());
    if (on)
        debuggerOf(debugger)->requestPause();
    else
        debuggerOf(debugger)->cancelRequest();
}

// Any thread: asks for a pause (1) or stops what a paused VM evaluates (0).
extern "C" void rjs_debugger_post(void* debugger, int32_t pause)
{
    debuggerOf(debugger)->post(pause);
}

extern "C" int32_t rjs_debugger_break_here(void* debugger)
{
    Locked lock(debuggerOf(debugger)->vm());
    return debuggerOf(debugger)->breakHere();
}

extern "C" int32_t rjs_debugger_bind(void* debugger, uint32_t id, uint32_t script, uint32_t line, uint32_t column, const char* condition, size_t conditionLength, const char* log, size_t logLength, uint32_t* at)
{
    Locked lock(debuggerOf(debugger)->vm());
    return debuggerOf(debugger)->bind(id, script, line, column, condition ? fromRust(condition, conditionLength) : WTF::String(), log ? fromRust(log, logLength) : WTF::String(), at);
}

extern "C" void rjs_debugger_unbind(void* debugger, uint32_t id)
{
    Locked lock(debuggerOf(debugger)->vm());
    debuggerOf(debugger)->unbind(id);
}

extern "C" int32_t rjs_debugger_places(void* debugger, uint32_t script, const uint32_t* range, void* out, void (*add)(void*, uint32_t, uint32_t))
{
    Locked lock(debuggerOf(debugger)->vm());
    return debuggerOf(debugger)->places(script, range[0], range[1], range[2], range[3], out, add);
}

extern "C" int32_t rjs_debugger_source(void* debugger, uint32_t script, void* out, void (*take)(void*, const Text*))
{
    Locked lock(debuggerOf(debugger)->vm());
    return debuggerOf(debugger)->source(script, out, take);
}

// The number of the pause the VM is stopped at, else 0.
extern "C" uint64_t rjs_debugger_pause_number(void* debugger)
{
    return debuggerOf(debugger)->pauseNumber();
}

extern "C" int32_t rjs_debugger_is_paused(void* global)
{
    return rjsDebuggerIsPaused(globalOf(global)->vm());
}

extern "C" void rjs_debugger_at_rest(void* global)
{
    VM& vm = globalOf(global)->vm();
    if (!RjsDebugger::of(vm))
        return;
    Locked lock(vm);
    rjsDebuggerAtRest(vm);
}

#define RJS_AT_PAUSE() \
    auto* self = debuggerOf(debugger); \
    if (!self->isAt(pause)) \
        return Status::Stale; \
    Locked lock(self->vm());

extern "C" int32_t rjs_debugger_frames(void* debugger, uint64_t pause, uint32_t from, uint32_t limit, uint32_t* total, void* out, void (*add)(void*, const FrameInfo*))
{
    RJS_AT_PAUSE()
    *total = self->frames(from, limit, out, add);
    return Status::Ok;
}

extern "C" int32_t rjs_debugger_async_frames(void* debugger, uint64_t pause, uint32_t limit, void* out, void (*add)(void*, const FrameInfo*))
{
    RJS_AT_PAUSE()
    self->asyncFrames(limit, out, add);
    return Status::Ok;
}

extern "C" int32_t rjs_debugger_this(void* debugger, uint64_t pause, uint32_t frame, void* out, void (*take)(void*, const Preview*))
{
    RJS_AT_PAUSE()
    return self->thisOf(frame, out, take);
}

extern "C" int32_t rjs_debugger_scopes(void* debugger, uint64_t pause, uint32_t frame, void* out, void (*add)(void*, const ScopeInfo*))
{
    RJS_AT_PAUSE()
    return self->scopes(frame, out, add);
}

extern "C" int32_t rjs_debugger_variables(void* debugger, uint64_t pause, uint32_t frame, uint32_t scope, uint32_t limit, uint32_t* total, void* out, void (*add)(void*, const VariableInfo*))
{
    RJS_AT_PAUSE()
    return self->variables(frame, scope, limit, total, out, add);
}

extern "C" int32_t rjs_debugger_set_variable(void* debugger, uint64_t pause, uint32_t frame, uint32_t scope, const char* name, size_t length, uint32_t handle, uint64_t* error)
{
    RJS_AT_PAUSE()
    return self->setVariable(frame, scope, fromRust(name, length), handle, error);
}

extern "C" int32_t rjs_debugger_evaluate(void* debugger, uint64_t pause, uint32_t frame, const char* code, size_t length, uint32_t* threw, void* out, void (*take)(void*, const Preview*))
{
    RJS_AT_PAUSE()
    return self->evaluate(frame, fromRust(code, length), threw, out, take);
}

extern "C" int32_t rjs_debugger_properties(void* debugger, uint64_t pause, uint32_t handle, uint32_t limit, uint32_t* total, void* out, void (*add)(void*, const PropertyInfo*), void (*prototype)(void*, const Preview*))
{
    RJS_AT_PAUSE()
    return self->properties(handle, limit, total, out, add, prototype);
}

extern "C" int32_t rjs_debugger_exception(void* debugger, uint64_t pause, void* out, void (*take)(void*, const Preview*))
{
    RJS_AT_PAUSE()
    self->exceptionHere(out, take);
    return Status::Ok;
}

extern "C" int32_t rjs_debugger_hold(void* debugger, uint64_t pause, uint64_t value, void* out, void (*take)(void*, const Preview*))
{
    RJS_AT_PAUSE()
    self->preview(JSValue::decode(value), out, take);
    return Status::Ok;
}

extern "C" int32_t rjs_debugger_held(void* debugger, uint64_t pause, uint32_t handle, uint64_t* value)
{
    RJS_AT_PAUSE()
    JSValue found;
    if (!self->held(handle, found))
        return Status::BadArg;
    *value = JSValue::encode(found);
    return Status::Ok;
}
