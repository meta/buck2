/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java.abi.source.api;

import com.facebook.infer.annotation.Nullsafe;
import java.util.Collection;
import java.util.Collections;
import java.util.HashSet;
import java.util.Objects;
import java.util.Set;
import javax.annotation.processing.Completion;
import javax.annotation.processing.ProcessingEnvironment;
import javax.annotation.processing.Processor;
import javax.annotation.processing.RoundEnvironment;
import javax.lang.model.SourceVersion;
import javax.lang.model.element.AnnotationMirror;
import javax.lang.model.element.Element;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.TypeElement;
import javax.tools.JavaFileObject;

/**
 * Records the types that annotation processors which do not affect the ABI generate in a library
 * compile. Source-only ABI generation does not run those processors, so these types are missing
 * from the source-only ABI.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
public final class NonAbiProcessorOutputs {
  private final Set<String> generatedTypes = new HashSet<>();
  private boolean wrappedProcessorRunning = false;

  /**
   * Wraps {@code processor}, which does not affect the ABI, so that the types it generates are
   * recorded. The wrapper passes the compiler's own {@link ProcessingEnvironment} through, so a
   * processor that needs javac's implementation of it keeps working.
   */
  public Processor wrap(Processor processor) {
    return new RecordingProcessor(processor);
  }

  /**
   * Records {@code className} when a wrapped processor creates a source or class file under that
   * name. The compilation's file manager calls this for every Java output it is asked for.
   */
  public void onJavaFileForOutput(String className, JavaFileObject.Kind kind) {
    if (wrappedProcessorRunning
        && (kind == JavaFileObject.Kind.SOURCE || kind == JavaFileObject.Kind.CLASS)) {
      generatedTypes.add(className);
    }
  }

  /**
   * Records the types of a generated-source archive that only processors which do not affect the
   * ABI generated, such as KSP output when every KSP processor of the target is marked so.
   */
  public void recordGeneratedTypes(Collection<String> typeNames) {
    generatedTypes.addAll(typeNames);
  }

  /** The names of the recorded types. The view reflects types recorded later. */
  public Set<String> getGeneratedTypes() {
    return Collections.unmodifiableSet(generatedTypes);
  }

  private class RecordingProcessor implements Processor {
    private final Processor delegate;

    private RecordingProcessor(Processor delegate) {
      this.delegate = delegate;
    }

    @Override
    public Set<String> getSupportedOptions() {
      return delegate.getSupportedOptions();
    }

    @Override
    public Set<String> getSupportedAnnotationTypes() {
      return delegate.getSupportedAnnotationTypes();
    }

    @Override
    public SourceVersion getSupportedSourceVersion() {
      return delegate.getSupportedSourceVersion();
    }

    @Override
    public void init(ProcessingEnvironment processingEnv) {
      wrappedProcessorRunning = true;
      try {
        delegate.init(processingEnv);
      } finally {
        wrappedProcessorRunning = false;
      }
    }

    @Override
    public boolean process(Set<? extends TypeElement> annotations, RoundEnvironment roundEnv) {
      wrappedProcessorRunning = true;
      try {
        return delegate.process(annotations, roundEnv);
      } finally {
        wrappedProcessorRunning = false;
      }
    }

    @Override
    public Iterable<? extends Completion> getCompletions(
        Element element, AnnotationMirror annotation, ExecutableElement member, String userText) {
      return Objects.requireNonNull(delegate.getCompletions(element, annotation, member, userText));
    }
  }
}
