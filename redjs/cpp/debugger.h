// What glue.cpp asks of debugger.cpp (feature `debugger`). All on the VM's thread, except
// rjsDebuggerInterrupt.
#pragma once

namespace JSC {
class VM;
}

// Before the first VM exists: JSC freezes the page that holds the hook when it makes one.
void rjsDebuggerInstallTrap();
// Script of `vm` is stopped, or its debugger is evaluating a condition: no job may run.
bool rjsDebuggerIsPaused(JSC::VM&);
// The VM is between tasks: picks up a pause request and finishes what waited for that.
void rjsDebuggerAtRest(JSC::VM&);
// A VM of this thread is stopped at a pause, further up the stack.
bool rjsDebuggerHoldsThread();
// JSC gives up a step over an `await` with a one second timer on this thread's run loop.
void rjsDebuggerKeepAwaitSteps();
// Makes script that a paused VM evaluates look at a termination request. Any thread.
void rjsDebuggerInterrupt(JSC::VM&);
// The VM is about to be destroyed.
void rjsDebuggerForgetVM(JSC::VM&);
// After a host function: goes on ending an evaluation that was stopped.
void rjsDebuggerStopAgain(JSC::VM&);
