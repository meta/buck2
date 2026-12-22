/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#include <Python.h>
#include <stdlib.h>
#include <sys/time.h>
#ifdef __linux__
#include <sys/stat.h>
#endif

#include <functional>
#include <optional>
#include <string>

namespace {

std::optional<int> MaybeGetExitCode(PyStatus* status, PyConfig* config) {
  if (PyStatus_IsExit(*status)) {
    return status->exitcode;
  }
  PyConfig_Clear(config);
  Py_ExitStatusException(*status);
}

#if defined(__linux__) && defined(FB_PYTHON_USE_OPENSSL3)
void MaybeInsertOpenssl3LibDynload() {
  PyObject* sys_path = PySys_GetObject("path");
  if (sys_path == nullptr || !PyList_Check(sys_path)) {
    return;
  }

  PyObject* sysconfig = PyImport_ImportModule("sysconfig");
  if (sysconfig == nullptr) {
    PyErr_Clear();
    return;
  }
  PyObject* py_platstdlib =
      PyObject_CallMethod(sysconfig, "get_path", "s", "platstdlib");
  Py_DECREF(sysconfig);
  if (py_platstdlib == nullptr || !PyUnicode_Check(py_platstdlib)) {
    Py_XDECREF(py_platstdlib);
    PyErr_Clear();
    return;
  }

  const char* platstdlib = PyUnicode_AsUTF8(py_platstdlib);
  std::string base = platstdlib != nullptr ? platstdlib : "";
  Py_DECREF(py_platstdlib);
  if (base.empty()) {
    PyErr_Clear();
    return;
  }

  const std::string openssl3_dir = base + "/lib-dynload-openssl3";
  struct stat st{};
  if (stat(openssl3_dir.c_str(), &st) != 0 || !S_ISDIR(st.st_mode)) {
    return;
  }

  PyObject* py_openssl3 = PyUnicode_FromStringAndSize(
      openssl3_dir.data(), static_cast<Py_ssize_t>(openssl3_dir.size()));
  if (py_openssl3 == nullptr) {
    PyErr_Clear();
    return;
  }
  if (PySequence_Contains(sys_path, py_openssl3) != 0) {
    PyErr_Clear();
    Py_DECREF(py_openssl3);
    return;
  }

  // Insert immediately before lib-dynload (not index 0) so live PARs'
  // `del sys.path[0]` in __run_lpar_main__.py does not remove this entry.
  const std::string dynload_dir = base + "/lib-dynload";
  PyObject* py_dynload = PyUnicode_FromStringAndSize(
      dynload_dir.data(), static_cast<Py_ssize_t>(dynload_dir.size()));
  Py_ssize_t insert_idx = -1;
  if (py_dynload != nullptr) {
    insert_idx = PySequence_Index(sys_path, py_dynload);
    Py_DECREF(py_dynload);
  }
  if (insert_idx < 0) {
    PyErr_Clear();
    insert_idx = PyList_Size(sys_path) > 0 ? 1 : 0;
  }
  if (PyList_Insert(sys_path, insert_idx, py_openssl3) != 0) {
    PyErr_Clear();
  }
  Py_DECREF(py_openssl3);
}
#endif

} // namespace

PyMODINIT_FUNC PyInit__static_extension_utils();

int main(int argc, char* argv[]) {
  PyStatus status;
  PyConfig config;

  PyConfig_InitPythonConfig(&config);

  status = PyConfig_SetBytesString(&config, &config.program_name, argv[0]);
  if (PyStatus_Exception(status)) {
    if (auto exit_code = MaybeGetExitCode(&status, &config)) {
      return *exit_code;
    }
  }

  status = PyConfig_SetBytesArgv(&config, argc, argv);
  if (PyStatus_Exception(status)) {
    if (auto exit_code = MaybeGetExitCode(&status, &config)) {
      return *exit_code;
    }
  }

  // Read all configuration at once.
  status = PyConfig_Read(&config);
  if (PyStatus_Exception(status)) {
    if (auto exit_code = MaybeGetExitCode(&status, &config)) {
      return *exit_code;
    }
  }

  // TODO (T129253406) We can do some code generation on build, we will have tho
  // full library name and the symbol name. FYI the currently we mangle symbol
  // names to avoid collision so PyInit_bye ->
  // PyInit_python_efficiency_experimental_linking_tests_bye
  // One issue with this is how we would resolve foo_bar.baz and foo.bar_baz in
  // both cases the name would be mangled to PyInit_foo_bar_baz...
  if (auto exit_code = PyImport_AppendInittab(
          "_static_extension_utils", PyInit__static_extension_utils);
      exit_code != 0) {
    PyErr_Print();
    fprintf(stderr, "Error: could not update inittab\n");
    return exit_code;
  }

  if (std::getenv("FB_NATIVE_PYTHON_DEBUG")) {
    fprintf(
        stderr,
        "Pausing for debugger, pid=%d. Press <return> to continue.\n",
        (int)getpid());
    fflush(stderr);
    getchar();
  }

  status = Py_InitializeFromConfig(&config);
  if (PyStatus_Exception(status)) {
    if (auto exit_code = MaybeGetExitCode(&status, &config)) {
      return *exit_code;
    }
  }

  PyConfig_Clear(&config);
#if defined(__linux__) && defined(FB_PYTHON_USE_OPENSSL3)
  MaybeInsertOpenssl3LibDynload();
#endif
  return Py_RunMain();
}
