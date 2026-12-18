/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

package com.facebook.buck.jvm.java.abi.source;

import com.facebook.buck.jvm.java.abi.source.CompletionSimulator.CompletedType;
import com.facebook.buck.jvm.java.abi.source.TreeBackedTypeResolutionSimulator.TreeBackedResolvedType;
import com.facebook.buck.jvm.java.abi.source.api.SourceOnlyAbiRuleInfoFactory.SourceOnlyAbiRuleInfo;
import com.facebook.buck.jvm.java.lang.model.BridgeMethod;
import com.facebook.buck.jvm.java.lang.model.ElementsExtended;
import com.facebook.buck.jvm.java.lang.model.ErasedTypes;
import com.facebook.buck.jvm.java.plugin.adapter.BuckJavacTask;
import com.facebook.infer.annotation.Nullsafe;
import com.sun.source.tree.AnnotationTree;
import com.sun.source.tree.ClassTree;
import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.tree.IdentifierTree;
import com.sun.source.tree.ImportTree;
import com.sun.source.tree.LineMap;
import com.sun.source.tree.MemberSelectTree;
import com.sun.source.tree.MethodTree;
import com.sun.source.tree.Scope;
import com.sun.source.tree.Tree;
import com.sun.source.tree.VariableTree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.TreePath;
import com.sun.source.util.TreePathScanner;
import com.sun.source.util.Trees;
import com.sun.tools.javac.api.BasicJavacTask;
import com.sun.tools.javac.code.Flags;
import com.sun.tools.javac.code.Symbol;
import com.sun.tools.javac.util.Context;
import com.sun.tools.javac.util.Log;
import java.lang.annotation.Retention;
import java.lang.annotation.RetentionPolicy;
import java.util.AbstractMap;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Deque;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.SortedMap;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.function.Consumer;
import java.util.function.Predicate;
import java.util.logging.Level;
import java.util.logging.Logger;
import java.util.stream.Collectors;
import javax.lang.model.element.AnnotationMirror;
import javax.lang.model.element.Element;
import javax.lang.model.element.ElementKind;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.Modifier;
import javax.lang.model.element.ModuleElement;
import javax.lang.model.element.Name;
import javax.lang.model.element.NestingKind;
import javax.lang.model.element.PackageElement;
import javax.lang.model.element.QualifiedNameable;
import javax.lang.model.element.TypeElement;
import javax.lang.model.element.TypeParameterElement;
import javax.lang.model.element.VariableElement;
import javax.lang.model.type.ArrayType;
import javax.lang.model.type.DeclaredType;
import javax.lang.model.type.ExecutableType;
import javax.lang.model.type.IntersectionType;
import javax.lang.model.type.TypeKind;
import javax.lang.model.type.TypeMirror;
import javax.lang.model.type.TypeVariable;
import javax.lang.model.type.WildcardType;
import javax.lang.model.util.ElementFilter;
import javax.lang.model.util.Elements;
import javax.lang.model.util.Types;
import javax.tools.Diagnostic;
import org.jspecify.annotations.Nullable;

/**
 * Validates the type and compile-time-constant references in the non-private interface of classes
 * being compiled in the current compilation run, ensuring that they are compatible with correctly
 * generating ABIs from source. When generating ABIs from source, we may be missing some (or most)
 * dependencies.
 *
 * <p>In order to be compatible, type references to missing classes in the non-private interface of
 * a class being compiled must be one of the following:
 *
 * <ul>
 *   <li>The fully-qualified name of the type
 *   <li>The simple name of a type that appears in an import statement
 *   <li>The simple name of a top-level type in the same package as the type being compiled
 * </ul>
 *
 * <p>In order to be compatible, compile-time constants in missing classes may not be referenced
 * from the non-private interface of a class being compiled.
 */
@Nullsafe(Nullsafe.Mode.LOCAL)
class InterfaceValidator {
  private static final Logger LOG = Logger.getLogger(InterfaceValidator.class.getName());

  private final ElementsExtended elements;
  private final Diagnostic.Kind messageKind;
  private final Types types;
  private final Trees trees;
  private final SourceOnlyAbiRuleInfo ruleInfo;
  private final FileManagerSimulator fileManager;
  private final CompilerTypeResolutionSimulator compilerResolver;
  private final boolean reducedClasspathChecksOnly;
  private final Set<String> typesFromNonAbiProcessors;
  private final BridgeCheckSkips bridgeCheckSkips = new BridgeCheckSkips();
  private final DeferredBridgeChecks bridgeChecks;
  // The bridge checks run after javac has finished, when it may no longer map source classes to
  // their trees, so the classes declared in this compilation are recorded while it enters them.
  private final Set<TypeElement> sourceTypes = new HashSet<>();

  /** Makes reading javac's log fail when the validator is created, for tests. */
  static volatile boolean javacLogFailureForTesting = false;

  /** Makes the bridge method checks find no way to drop javac's diagnostics, for tests. */
  static volatile boolean discardUnavailableForTesting = false;

  /** Makes installing the handler that drops javac's diagnostics fail, for tests. */
  static volatile boolean discardHandlerFailureForTesting = false;

  /** Runs inside the bridge method check of each class, so tests can make the check throw. */
  @Nullable static volatile Consumer<TypeElement> bridgeCheckFaultForTesting = null;

  /** Sees each class whose bridge methods the check computes, for tests. */
  @Nullable static volatile Consumer<TypeElement> bridgeComputationForTesting = null;

  public InterfaceValidator(
      Diagnostic.Kind messageKind, BuckJavacTask task, SourceOnlyAbiRuleInfo ruleInfo) {
    this(messageKind, task, ruleInfo, false, Collections.emptySet());
  }

  public InterfaceValidator(
      Diagnostic.Kind messageKind,
      BuckJavacTask task,
      SourceOnlyAbiRuleInfo ruleInfo,
      boolean reducedClasspathChecksOnly,
      Set<String> typesFromNonAbiProcessors) {
    this(
        messageKind,
        task,
        ruleInfo,
        reducedClasspathChecksOnly,
        typesFromNonAbiProcessors,
        Runnable::run);
  }

  /**
   * @param untrackedReads runs the bridge method checks so that the class files they read are not
   *     recorded as used by this compilation.
   */
  public InterfaceValidator(
      Diagnostic.Kind messageKind,
      BuckJavacTask task,
      SourceOnlyAbiRuleInfo ruleInfo,
      boolean reducedClasspathChecksOnly,
      Set<String> typesFromNonAbiProcessors,
      Consumer<Runnable> untrackedReads) {
    this.messageKind = messageKind;
    this.reducedClasspathChecksOnly = reducedClasspathChecksOnly;
    this.typesFromNonAbiProcessors = typesFromNonAbiProcessors;
    trees = task.getTrees();
    types = task.getTypes();
    elements = task.getElements();
    this.ruleInfo = ruleInfo;
    fileManager = new FileManagerSimulator(elements, trees, ruleInfo);
    compilerResolver = new CompilerTypeResolutionSimulator(trees, fileManager);
    Log javacLog = null;
    String noLogReason = "no javac log to drop diagnostics into";
    try {
      if (javacLogFailureForTesting) {
        throw new LinkageError("simulated");
      }
      JavacTask compilerTask = task.getWrappedTask();
      if (compilerTask instanceof BasicJavacTask) {
        Context context = ((BasicJavacTask) compilerTask).getContext();
        if (context != null) {
          javacLog = Log.instance(context);
        }
      }
    } catch (LinkageError | RuntimeException e) {
      // Another javac's internals: without its log, the bridge checks do not run.
      javacLog = null;
      noLogReason = e.getClass().getName();
    }
    bridgeChecks =
        new DeferredBridgeChecks(
            messageKind, javacLog, noLogReason, bridgeCheckSkips, untrackedReads, trees);
  }

  public void validate(List<? extends CompilationUnitTree> compilationUnits) {
    InterfaceScanner interfaceScanner = new InterfaceScanner(trees, reducedClasspathChecksOnly);
    for (CompilationUnitTree compilationUnit : compilationUnits) {
      new TreePathScanner<Void, Void>() {
        @Override
        public Void visitClass(ClassTree node, Void unused) {
          Element element = trees.getElement(getCurrentPath());
          if (element instanceof TypeElement) {
            sourceTypes.add((TypeElement) element);
          }
          return super.visitClass(node, unused);
        }
      }.scan(compilationUnit, null);
    }
    for (CompilationUnitTree compilationUnit : compilationUnits) {
      ValidatingListener listener =
          new ValidatingListener(
              messageKind,
              elements,
              types,
              trees,
              ruleInfo,
              fileManager,
              compilerResolver,
              compilationUnit,
              reducedClasspathChecksOnly,
              typesFromNonAbiProcessors,
              bridgeCheckSkips,
              sourceTypes,
              bridgeChecks);
      interfaceScanner.findReferences(compilationUnit, listener);
      listener.reportStarImports();
    }
  }

  /**
   * Runs the bridge method checks once javac has finished the compilation, reports their findings
   * as {@code messageKind} and notes the skipped classes. Bridge computation reads class files
   * javac may never need, and reading one can make javac warn, which fails a compile with {@code
   * -Werror}. Run after every read javac makes itself, the checks can only read what javac never
   * needed, so what javac reports while they run is dropped without changing the compile's result.
   * A compile javac fails already fails the build, so its checks are dropped; they report once it
   * compiles.
   *
   * @param javacGeneratedClasses javac has generated the classes, so each holds every bridge method
   *     javac gives it, and a class without one is not checked
   */
  public void finishBridgeChecks(boolean javacGeneratedClasses) {
    if (bridgeChecks.javacReportedErrors()) {
      bridgeChecks.dropAll();
      return;
    }
    bridgeChecks.runAll(javacGeneratedClasses);
    bridgeCheckSkips.report(trees);
  }

  /**
   * The classes to name for a bridge that source-only ABI generation loses: the fewest of {@code
   * involved}, up to three, for which {@code restores} holds, else all of them when it holds for
   * all of them; null when it holds for none of these, so the providers that restore the bridge are
   * not known.
   */
  @Nullable
  static <T> Set<T> restoringClasses(List<T> involved, Predicate<List<T>> restores) {
    for (int size = 1; size <= Math.min(3, involved.size()); size++) {
      for (List<T> combination : combinations(involved, size)) {
        if (restores.test(combination)) {
          return new HashSet<>(combination);
        }
      }
    }
    if (involved.size() > 3 && restores.test(involved)) {
      return new HashSet<>(involved);
    }
    return null;
  }

  private static <T> List<List<T>> combinations(List<T> items, int size) {
    List<List<T>> result = new ArrayList<>();
    if (size == 0) {
      result.add(new ArrayList<>());
      return result;
    }
    for (int i = 0; i <= items.size() - size; i++) {
      for (List<T> rest : combinations(items.subList(i + 1, items.size()), size - 1)) {
        rest.add(0, items.get(i));
        result.add(rest);
      }
    }
    return result;
  }

  /** The bridge method checks waiting for javac to finish the compilation. */
  private static class DeferredBridgeChecks {
    private final Diagnostic.Kind messageKind;
    @Nullable private final Log log;
    private final String noLogReason;
    private final BridgeCheckSkips skips;
    private final List<Map.Entry<TreePath, Runnable>> pending = new ArrayList<>();
    private final List<Runnable> findings = new ArrayList<>();
    private final Map<String, SuperclassLostBridges> superclassLostBridges = new TreeMap<>();
    private final Trees trees;

    private final Consumer<Runnable> untrackedReads;
    private boolean javacGeneratedClasses;

    DeferredBridgeChecks(
        Diagnostic.Kind messageKind,
        @Nullable Log log,
        String noLogReason,
        BridgeCheckSkips skips,
        Consumer<Runnable> untrackedReads,
        Trees trees) {
      this.messageKind = messageKind;
      this.untrackedReads = untrackedReads;
      this.log = log;
      this.noLogReason = noLogReason;
      this.skips = skips;
      this.trees = trees;
    }

    /**
     * Records the bridges {@code subclass} re-emits because {@code superclass}'s ABI lacks them.
     * Each superclass gets one finding after all checks, naming every such bridge of the
     * compilation.
     */
    void superclassLostBridges(
        TypeElement superclass,
        Set<String> bridges,
        Set<String> bridgedTypes,
        TypeElement subclass,
        TreePath subclassPath) {
      SuperclassLostBridges lost =
          superclassLostBridges.computeIfAbsent(
              superclass.getQualifiedName().toString(), it -> new SuperclassLostBridges());
      lost.bridges.addAll(bridges);
      lost.bridgedTypes.addAll(bridgedTypes);
      lost.subclasses.putIfAbsent(subclass.getQualifiedName().toString(), subclassPath);
    }

    private void reportSuperclassLostBridges() {
      for (Map.Entry<String, SuperclassLostBridges> entry : superclassLostBridges.entrySet()) {
        String superclass = entry.getKey();
        SuperclassLostBridges lost = entry.getValue();
        TreePath path = lost.subclasses.values().iterator().next();
        String finding =
            String.format(
                "The ABI of %s lacks bridge methods javac gives it, so javac re-emits them in its"
                    + " subclasses %s.\n"
                    + "Bridge methods: %s, declared by %s\n"
                    + "The target that provides %s reports the types its reduced classpath lacks in"
                    + " its own compile; their providers in its source_only_abi_deps restore these"
                    + " bridges.\n"
                    + "KOSABI_JASABI_SUPERCLASS_LOST_BRIDGES: %s: %s",
                superclass,
                String.join(", ", lost.subclasses.keySet()),
                String.join(", ", lost.bridges),
                String.join(", ", lost.bridgedTypes),
                superclass,
                superclass,
                String.join(", ", lost.bridgedTypes));
        findings.add(
            () ->
                trees.printMessage(
                    messageKind, finding, path.getLeaf(), path.getCompilationUnit()));
      }
      superclassLostBridges.clear();
    }

    void defer(TreePath path, Runnable check) {
      pending.add(new AbstractMap.SimpleImmutableEntry<>(path, check));
    }

    boolean javacReportedErrors() {
      Log currentLog = log;
      return currentLog != null && currentLog.nerrors > 0;
    }

    void dropAll() {
      pending.clear();
      findings.clear();
      superclassLostBridges.clear();
    }

    void report(Runnable finding) {
      findings.add(finding);
    }

    void runAll(boolean javacGeneratedClasses) {
      if (pending.isEmpty()) {
        return;
      }
      this.javacGeneratedClasses = javacGeneratedClasses;
      List<Map.Entry<TreePath, Runnable>> checks = new ArrayList<>(pending);
      pending.clear();
      Log currentLog = discardUnavailableForTesting ? null : log;
      // Without a way to drop what javac reports while they run, the checks do not run.
      if (currentLog == null) {
        skips.recordNotRun(
            checks.get(0).getKey(),
            discardUnavailableForTesting ? "no javac log to drop diagnostics into" : noLogReason);
        return;
      }
      Log.DiagnosticHandler discard;
      try {
        if (discardHandlerFailureForTesting) {
          throw new LinkageError("simulated");
        }
        // javac 21 declares the handler static, taking the log; later javac nests it in the log.
        // Either way its constructor takes the log, and constructing it installs it.
        discard =
            Log.DiscardDiagnosticHandler.class
                .getDeclaredConstructor(Log.class)
                .newInstance(currentLog);
      } catch (ReflectiveOperationException | RuntimeException | LinkageError e) {
        skips.recordNotRun(checks.get(0).getKey(), e.getClass().getName());
        return;
      }
      try {
        untrackedReads.accept(
            () -> {
              for (Map.Entry<TreePath, Runnable> check : checks) {
                check.getValue().run();
              }
            });
      } finally {
        currentLog.popDiagnosticHandler(discard);
      }
      reportSuperclassLostBridges();
      List<Runnable> toReport = new ArrayList<>(findings);
      findings.clear();
      for (Runnable finding : toReport) {
        finding.run();
      }
    }
  }

  /** The bridges the subclasses of this compilation re-emit for one superclass, sorted. */
  private static class SuperclassLostBridges {
    final Set<String> bridges = new TreeSet<>();
    final Set<String> bridgedTypes = new TreeSet<>();
    final SortedMap<String, TreePath> subclasses = new TreeMap<>();
  }

  /** The classes whose bridge method check stopped on an unexpected failure and was skipped. */
  public int getBridgeCheckSkips() {
    return bridgeCheckSkips.count;
  }

  /**
   * The class a type erases to, or null for primitives, void and a wildcard without an upper bound.
   * Arrays are unwrapped however deeply they nest, and a type variable whose bounds lead back to it
   * erases to null.
   */
  @Nullable
  static TypeElement erasedClass(TypeMirror type) {
    Set<Element> typeVariables = new HashSet<>();
    while (true) {
      switch (type.getKind()) {
        case DECLARED:
          return (TypeElement) ((DeclaredType) type).asElement();
        case ARRAY:
          type = ((ArrayType) type).getComponentType();
          break;
        case TYPEVAR:
          if (!typeVariables.add(((TypeVariable) type).asElement())) {
            return null;
          }
          type = ((TypeVariable) type).getUpperBound();
          break;
        case INTERSECTION:
          type = ((IntersectionType) type).getBounds().get(0);
          break;
        case WILDCARD:
          TypeMirror bound = ((WildcardType) type).getExtendsBound();
          if (bound == null) {
            return null;
          }
          type = bound;
          break;
        // $CASES-OMITTED$
        default:
          return null;
      }
    }
  }

  /**
   * Whether {@code type} inherits {@code method}: a method of {@code type} itself always; a private
   * method never; a static method of an interface never; a protected or other public method always;
   * a package-private one only when {@code type} and every class on its superclass chain up to the
   * method's class are in the method's package. After MethodSymbol.isInheritedIn (Symbol.java, JDK
   * 21 lines 2197-2203; JDK 25.0.5.1 lines 2206-2212) and Symbol.isInheritedIn (JDK 21 line 653;
   * JDK 25.0.5.1 line 673), with two differences: javac never lets an interface inherit a protected
   * or package-private method, and it treats an erroneous class on the chain as inheriting; callers
   * here pass classes of a complete classpath. (the cited methods' bytecode is identical in JDK 21
   * and 25.0.5.1; Buck runs the bundled Temurin 25.0.5.1.)
   */
  static boolean isInheritedIn(Elements elements, ExecutableElement method, TypeElement type) {
    TypeElement methodOwner = (TypeElement) method.getEnclosingElement();
    if (methodOwner == type) {
      return true;
    }
    Set<Modifier> modifiers = method.getModifiers();
    if (modifiers.contains(Modifier.PRIVATE)) {
      return false;
    }
    if (modifiers.contains(Modifier.STATIC) && methodOwner.getKind().isInterface()) {
      return false;
    }
    if (modifiers.contains(Modifier.PUBLIC) || modifiers.contains(Modifier.PROTECTED)) {
      return true;
    }
    PackageElement methodPackage = elements.getPackageOf(method);
    for (TypeElement current = type;
        current != null && current != methodOwner;
        current = superclassOf(current)) {
      if (!elements.getPackageOf(current).equals(methodPackage)) {
        return false;
      }
    }
    return true;
  }

  /** The class {@code type} extends, or null for {@code Object}, interfaces and the like. */
  @Nullable
  static TypeElement superclassOf(TypeElement type) {
    TypeMirror superclass = type.getSuperclass();
    return superclass.getKind() == TypeKind.DECLARED
        ? (TypeElement) ((DeclaredType) superclass).asElement()
        : null;
  }

  /**
   * The classes whose bridge method check failed unexpectedly in this compilation. They are
   * reported in one note, so a failure that disables the check shows in every compile log.
   */
  private static class BridgeCheckSkips {
    private int count;
    @Nullable private String firstType;
    @Nullable private String firstFailure;
    @Nullable private TreePath firstPath;
    @Nullable private String notRunReason;
    @Nullable private TreePath notRunPath;

    void record(TypeElement type, TreePath path, Throwable failure) {
      if (count++ == 0) {
        firstType = type.getQualifiedName().toString();
        firstFailure = failure.getClass().getName();
        firstPath = path;
      }
      LOG.log(Level.FINE, "Skipped the bridge method check of " + type.getQualifiedName(), failure);
    }

    void recordNotRun(TreePath path, String reason) {
      notRunReason = reason;
      notRunPath = path;
    }

    void report(Trees trees) {
      TreePath notRun = notRunPath;
      if (notRun != null) {
        trees.printMessage(
            Diagnostic.Kind.NOTE,
            "Bridge method check did not run: " + notRunReason,
            notRun.getLeaf(),
            notRun.getCompilationUnit());
        return;
      }
      TreePath path = firstPath;
      if (count == 0 || path == null) {
        return;
      }
      trees.printMessage(
          Diagnostic.Kind.NOTE,
          String.format(
              "Bridge method check skipped %d classes: %s: %s", count, firstType, firstFailure),
          path.getLeaf(),
          path.getCompilationUnit());
    }
  }

  private static class ValidatingListener implements InterfaceScanner.Listener {
    private final Diagnostic.Kind messageKind;
    private final ElementsExtended elements;
    private final Types types;
    private final Trees trees;
    private final SourceOnlyAbiRuleInfo ruleInfo;
    private final TreeBackedTypeResolutionSimulator treeBackedResolver;
    private final FileManagerSimulator fileManager;
    private final CompletionSimulator completer;
    private final CompilerTypeResolutionSimulator compilerResolver;
    private final ImportsTracker imports;
    private final boolean reducedClasspathChecksOnly;
    private final Set<String> typesFromNonAbiProcessors;
    private final BridgeCheckSkips bridgeCheckSkips;
    private final Set<TypeElement> sourceTypes;
    // Missing classes that a simulation assumes on the reduced classpath, to find the providers
    // that restore a bridge; empty otherwise.
    private final Set<TypeElement> assumedProvided = new HashSet<>();
    private final DeferredBridgeChecks bridgeChecks;
    private final Map<TypeElement, Set<TypeElement>> exposedSupertypes = new HashMap<>();
    private final Map<TypeElement, Set<TypeElement>> subclassableSupertypes = new HashMap<>();
    private final Map<CompilationUnitTree, UnitImports> importsByUnit = new HashMap<>();
    private final CompilationUnitTree compilationUnit;
    private final PackageElement enclosingPackage;
    private final Map<TypeElement, TreePath> staticStarImports = new HashMap<>();
    private final Map<Tree, StarImport> starImports = new LinkedHashMap<>();
    private final Map<Tree, Shadowing> shadowings = new LinkedHashMap<>();
    private final Map<TypeElement, Shadowing> implicitShadowings = new LinkedHashMap<>();

    public ValidatingListener(
        Diagnostic.Kind messageKind,
        ElementsExtended elements,
        Types types,
        Trees trees,
        SourceOnlyAbiRuleInfo ruleInfo,
        FileManagerSimulator fileManager,
        CompilerTypeResolutionSimulator compilerResolver,
        CompilationUnitTree compilationUnit,
        boolean reducedClasspathChecksOnly,
        Set<String> typesFromNonAbiProcessors,
        BridgeCheckSkips bridgeCheckSkips,
        Set<TypeElement> sourceTypes,
        DeferredBridgeChecks bridgeChecks) {
      this.messageKind = messageKind;
      this.elements = elements;
      this.types = types;
      this.reducedClasspathChecksOnly = reducedClasspathChecksOnly;
      this.typesFromNonAbiProcessors = typesFromNonAbiProcessors;
      this.bridgeCheckSkips = bridgeCheckSkips;
      this.sourceTypes = sourceTypes;
      this.bridgeChecks = bridgeChecks;
      this.trees = trees;
      this.ruleInfo = ruleInfo;
      this.fileManager = fileManager;
      this.compilerResolver = compilerResolver;
      completer = new CompletionSimulator(fileManager);
      this.compilationUnit = compilationUnit;
      enclosingPackage =
          (PackageElement) Objects.requireNonNull(trees.getElement(new TreePath(compilationUnit)));
      imports = new ImportsTracker(elements, types, enclosingPackage);
      treeBackedResolver = new TreeBackedTypeResolutionSimulator(elements, trees, compilationUnit);
    }

    @Override
    public void onTypeDeclared(TypeElement type, TreePath path) {
      if (reducedClasspathChecksOnly) {
        bridgeChecks.defer(path, () -> checkBridgeInputs(type, path));
        return;
      }
      ClassTree classTree = (ClassTree) path.getLeaf();

      // The compiler can handle superclasses and interfaces that are outright missing
      // (because it is possible for those to be generated by annotation processors).
      // However, if a superclass or interface is present, the compiler expects
      // the entire class hierarchy of that class/interface to also be present, and
      // gives a sketchy error if they are missing.
      Tree extendsClause = classTree.getExtendsClause();
      if (extendsClause != null) {
        ensureAbsentOrComplete(type.getSuperclass(), new TreePath(path, extendsClause));
      }

      List<? extends Tree> implementsClause = classTree.getImplementsClause();
      if (implementsClause != null) {
        List<? extends TypeMirror> interfaces = type.getInterfaces();
        for (int i = 0; i < implementsClause.size(); i++) {
          ensureAbsentOrComplete(interfaces.get(i), new TreePath(path, implementsClause.get(i)));
        }
      }
    }

    /**
     * Source-only ABI generation computes the bridge methods of a class from what the reduced
     * classpath resolves. Reports the bridges it cannot compute:
     *
     * <ul>
     *   <li>every bridge of a class with a transitive supertype off the reduced classpath, since
     *       the supertype's methods are unknown;
     *   <li>otherwise, a bridge to a method of a source type in this compilation whose erased
     *       signature, thrown types included, names a class off the reduced classpath, unless
     *       source-only ABI generation writes the bridge from a later method with that descriptor
     *       and the same thrown types;
     *   <li>a bridge whose implementation's parameters take a class off the reduced classpath from
     *       a type argument the class passes to the bridged method's class, when javac then loses
     *       the implementation to a method of the same name with the same arguments where they
     *       resolve (see {@link #implementationLossClasses});
     *   <li>a bridge that an overload naming a class off the reduced classpath takes away, by
     *       matching the method that implements or declares the bridged one there.
     * </ul>
     *
     * <p>javac gives a class one bridge per descriptor and takes it, thrown types included, from
     * the first method with that descriptor it bridges, so only that method decides the bridge.
     * Source-only ABI generation takes it from the first such method whose erasure it can compute.
     *
     * <p>A bridge that javac re-emits here because a superclass read from a class file lacks it is
     * reported once against that superclass: the superclass's own source-only ABI lost it, and an
     * edge in the superclass's target restores it for every subclass. A private class, or a class
     * nested in one, is reported only when code outside its top-level class can subclass a class
     * that inherits its methods: such a subclass, compiled against a source-only ABI that lacks one
     * of their bridges, adds that bridge itself. Nor is a class generated by an annotation
     * processor that does not affect the ABI, or a class nested in one: source-only ABI generation
     * does not run that processor, so no source-only ABI contains the class. Nor are the bridges of
     * a final class that no consumer calls (see {@link #noConsumerCallsTheBridgesOf}).
     */
    private void checkBridgeInputs(TypeElement type, TreePath path) {
      // An unexpected failure leaves the class undecided, which must never fail the compile: the
      // class is skipped, counted and noted.
      try {
        Consumer<TypeElement> fault = bridgeCheckFaultForTesting;
        if (fault != null) {
          fault.accept(type);
        }
        checkBridgeInputsOf(type, path);
      } catch (Throwable e) {
        // This includes javac's completion failure for a class file the check reads but the
        // compile never needs, and any other error: escaping a task listener, it would fail a
        // compile javac passes. Running out of memory and other VM failures stay fatal.
        if (e instanceof VirtualMachineError && !(e instanceof StackOverflowError)) {
          throw (VirtualMachineError) e;
        }
        bridgeCheckSkips.record(type, path, e);
      }
    }

    private void checkBridgeInputsOf(TypeElement type, TreePath path) {
      TypeElement topLevel = type;
      boolean inPrivateClass = false;
      for (Element scope = type;
          scope instanceof TypeElement;
          scope = scope.getEnclosingElement()) {
        NestingKind nestingKind = ((TypeElement) scope).getNestingKind();
        if (nestingKind == NestingKind.LOCAL || nestingKind == NestingKind.ANONYMOUS) {
          return;
        }
        inPrivateClass |= isPrivate(scope);
        topLevel = (TypeElement) scope;
      }
      if (inPrivateClass && !isReachableThroughAccessibleClass(type, topLevel)) {
        return;
      }
      if (typesFromNonAbiProcessors.contains(topLevel.getQualifiedName().toString())) {
        return;
      }
      // Every bridge this check reports is one javac gives the class, so a class javac generated
      // without any has none to lose.
      if (bridgeChecks.javacGeneratedClasses && !hasBridgeMembers(type)) {
        return;
      }
      Consumer<TypeElement> computation = bridgeComputationForTesting;
      if (computation != null) {
        computation.accept(type);
      }
      List<BridgeMethod> bridgeMethods = elements.getAllBridgeMethods(type);
      if (bridgeMethods.isEmpty()) {
        return;
      }

      Set<String> missingTypes = new TreeSet<>();
      collectMissingSupertypes(type, new HashSet<>(), missingTypes);
      Map<TypeElement, Set<String>> inheritedLostBridges = new HashMap<>();
      Map<TypeElement, Set<String>> inheritedBridgedTypes = new HashMap<>();
      List<BridgeMethod> ownBridges = new ArrayList<>();
      for (BridgeMethod bridgeMethod : bridgeMethods) {
        // With a missing transitive supertype, every bridge is this class's own finding.
        TypeElement superclass =
            missingTypes.isEmpty() ? lostInSuperclass(type, bridgeMethod) : null;
        if (superclass == null) {
          ownBridges.add(bridgeMethod);
        } else {
          inheritedLostBridges
              .computeIfAbsent(superclass, it -> new TreeSet<>())
              .add(describeBridge(bridgeMethod.to));
          inheritedBridgedTypes
              .computeIfAbsent(superclass, it -> new TreeSet<>())
              .add(owner(bridgeMethod.to).getQualifiedName().toString());
        }
      }
      if (!inheritedLostBridges.isEmpty()) {
        Tree extendsClause =
            path.getLeaf() instanceof ClassTree
                ? ((ClassTree) path.getLeaf()).getExtendsClause()
                : null;
        TreePath superclassPath = extendsClause == null ? path : new TreePath(path, extendsClause);
        for (Map.Entry<TypeElement, Set<String>> entry : inheritedLostBridges.entrySet()) {
          bridgeChecks.superclassLostBridges(
              entry.getKey(),
              entry.getValue(),
              inheritedBridgedTypes.getOrDefault(entry.getKey(), Collections.emptySet()),
              type,
              superclassPath);
        }
      }
      if (ownBridges.isEmpty()) {
        return;
      }
      if (noConsumerCallsTheBridgesOf(type, bridgeMethods, !missingTypes.isEmpty())) {
        return;
      }

      Set<String> lostBridges = new TreeSet<>();
      Set<String> unknownProviderBridges = new TreeSet<>();
      if (!missingTypes.isEmpty()) {
        for (BridgeMethod bridgeMethod : ownBridges) {
          lostBridges.add(describeBridge(bridgeMethod.to));
        }
      } else {
        TypeMirror typeMirror = type.asType();
        if (!(typeMirror instanceof DeclaredType)) {
          throw new IllegalStateException("Not a declared type: " + typeMirror);
        }
        // javac gives a class one bridge per descriptor. TransTypes.addBridges (JDK 21 lines
        // 406-410 and 418-427; JDK 25.0.5.1 lines 413-417 and 425-434; the cited methods' bytecode
        // is identical)
        // visits the members of each superclass and then that superclass's interfaces, depth first,
        // and then the class's own interfaces; addBridge (JDK 21 lines 234-280; JDK 25.0.5.1 lines
        // 241-287) builds the bridge, thrown types included, from the erasure of the first method
        // it bridges and enters it in the class, so a later method with that descriptor finds it
        // and adds nothing. The bridge model lists bridges in that order, so only the first one of
        // a descriptor decides the bridge.
        Set<String> decidedBridges = new HashSet<>();
        for (int i = 0; i < ownBridges.size(); i++) {
          BridgeMethod bridgeMethod = ownBridges.get(i);
          String bridge = describeBridge(bridgeMethod.to);
          if (!decidedBridges.add(bridge)) {
            continue;
          }
          ExecutableType asMember =
              executable(types.asMemberOf((DeclaredType) typeMirror, bridgeMethod.to));
          ExecutableType overridden = executable(bridgeMethod.to.asType());
          Set<TypeElement> compared =
              new HashSet<>(implementationLossClasses(type, bridgeMethod, asMember));
          if (sourceTypes.contains(owner(bridgeMethod.to))
              && !isWrittenFromALaterDeclaration(ownBridges, i, overridden)) {
            compared.addAll(signatureClasses(overridden));
            compared.addAll(thrownClasses(overridden));
          }
          Set<TypeElement> missing = new HashSet<>();
          for (TypeElement erased : compared) {
            if (isMissing(erased)) {
              missing.add(erased);
            }
          }
          boolean providersUnknown = false;
          if (missing.isEmpty()) {
            DecidingClasses deciding = classesOfDecidingOverloads(type, bridgeMethod, asMember);
            missing.addAll(deciding.classes);
            providersUnknown = deciding.providersUnknown;
          }
          if (missing.isEmpty() && !providersUnknown) {
            continue;
          }
          for (TypeElement erased : missing) {
            missingTypes.add(erased.getQualifiedName().toString());
          }
          if (providersUnknown) {
            unknownProviderBridges.add(bridge);
          }
          lostBridges.add(bridge);
        }
      }
      if (lostBridges.isEmpty()) {
        return;
      }

      String finding = bridgeFinding(type, lostBridges, unknownProviderBridges, missingTypes);
      bridgeChecks.report(
          () ->
              trees.printMessage(messageKind, finding, path.getLeaf(), path.getCompilationUnit()));
    }

    /**
     * Whether no class compiled against {@code type} calls or copies its bridges, so a source-only
     * ABI without them changes no consumer's class files: {@code type} is a final class (not an
     * enum, a record or an interface), and every bridge of the bridge model ({@link
     * ElementsExtended#getAllBridgeMethods}) differs from the method it calls only in its erased
     * return type, and calls a method that {@code type} declares or, when no supertype of {@code
     * type} is off the reduced classpath, that a public class declares.
     *
     * <p>No class can extend a final class and so copy its bridges, and javac and kotlinc compile a
     * call, a method or callable reference and a delegation to the method a bridge calls, never to
     * the bridge, since their member lookup skips synthetic methods. A record stays checked: javac
     * takes a record component's accessor from the first method with its name and no parameters,
     * which can be a bridge, so a record pattern compiles to a different call without it. So does a
     * bridge to a method a class that is not public declares, which an access bridge with that
     * method's descriptor may expose, and a bridge whose parameter types differ from its method's.
     * With a supertype off the reduced classpath, a bridge to an inherited method may be one that a
     * superclass's class file lacks, which this class's own finding is then the only report of.
     */
    private boolean noConsumerCallsTheBridgesOf(
        TypeElement type, List<BridgeMethod> bridgeMethods, boolean supertypeMissing) {
      if (type.getKind() != ElementKind.CLASS || !type.getModifiers().contains(Modifier.FINAL)) {
        return false;
      }
      for (BridgeMethod bridgeMethod : bridgeMethods) {
        TypeElement implementationOwner = owner(bridgeMethod.from);
        if (!isCovariantReturnBridge(bridgeMethod)
            || (implementationOwner != type
                && (supertypeMissing
                    || !implementationOwner.getModifiers().contains(Modifier.PUBLIC)))) {
          return false;
        }
      }
      return true;
    }

    /**
     * Whether {@code bridgeMethod}'s descriptor, the erasure of the method it bridges, differs from
     * the erasure of the method it calls only in its return type. An access bridge has the
     * descriptor of the method it calls.
     */
    private boolean isCovariantReturnBridge(BridgeMethod bridgeMethod) {
      ExecutableType bridge = executable(types.erasure(bridgeMethod.to.asType()));
      ExecutableType called = executable(types.erasure(bridgeMethod.from.asType()));
      List<? extends TypeMirror> bridgeParameters = bridge.getParameterTypes();
      List<? extends TypeMirror> calledParameters = called.getParameterTypes();
      if (bridgeParameters.size() != calledParameters.size()) {
        return false;
      }
      for (int i = 0; i < bridgeParameters.size(); i++) {
        if (!ErasedTypes.isSameType(types, bridgeParameters.get(i), calledParameters.get(i))) {
          return false;
        }
      }
      return !ErasedTypes.isSameType(types, bridge.getReturnType(), called.getReturnType());
    }

    /**
     * Whether source-only ABI generation writes the bridge that {@code ownBridges.get(first)}
     * decides as javac does, from a later method with the same descriptor. It leaves out a bridge
     * to a source method whose erased signature or thrown types name a class off the reduced
     * classpath, since javac has only an error type for that class, and writes the first remaining
     * bridge of each descriptor, taking its thrown types from the method it bridges. A class file
     * names every class of its methods' descriptors and thrown types.
     */
    private boolean isWrittenFromALaterDeclaration(
        List<BridgeMethod> ownBridges, int first, ExecutableType overridden) {
      String bridge = describeBridge(ownBridges.get(first).to);
      for (int i = first + 1; i < ownBridges.size(); i++) {
        ExecutableElement later = ownBridges.get(i).to;
        if (describeBridge(later).equals(bridge) && hasResolvedErasure(later)) {
          return erasedThrownTypes(executable(later.asType()))
              .equals(erasedThrownTypes(overridden));
        }
      }
      return false;
    }

    /** Whether source-only ABI generation can compute a bridge to {@code method}. */
    private boolean hasResolvedErasure(ExecutableElement method) {
      if (!sourceTypes.contains(owner(method))) {
        return true;
      }
      ExecutableType methodType = executable(method.asType());
      Set<TypeElement> named = signatureClasses(methodType);
      named.addAll(thrownClasses(methodType));
      for (TypeElement erased : named) {
        if (isMissing(erased)) {
          return false;
        }
      }
      return true;
    }

    private List<String> erasedThrownTypes(ExecutableType method) {
      List<String> result = new ArrayList<>();
      for (TypeMirror thrown : method.getThrownTypes()) {
        result.add(types.erasure(thrown).toString());
      }
      return result;
    }

    /**
     * The finding for {@code type}'s lost bridges. A class an annotation processor that does not
     * affect the ABI generates in this compilation has no provider to add: source-only ABI
     * generation lacks it because it does not run that processor.
     */
    private String bridgeFinding(
        TypeElement type,
        Set<String> lostBridges,
        Set<String> unknownProviderBridges,
        Set<String> missingTypes) {
      String unknownProviders =
          unknownProviderBridges.isEmpty()
              ? ""
              : String.format(
                  "This check could not determine which providers restore %s; providing the"
                      + " classes below may not be enough.\n",
                  String.join(", ", unknownProviderBridges));
      Set<String> generated = new TreeSet<>();
      Set<String> provided = new TreeSet<>();
      for (String missingType : missingTypes) {
        (isNamedFromNonAbiProcessor(missingType) ? generated : provided).add(missingType);
      }
      if (generated.isEmpty()) {
        return String.format(
            "Source-only ABI generation cannot compute bridge methods of %s, because types"
                + " that decide them are missing from the reduced classpath.\n"
                + "Bridge methods: %s\n"
                + "%s"
                + "Add the providers of the following classes to source_only_abi_deps in %s.\n"
                + "KOSABI_JASABI_MISSING_SUPERTYPES: %s",
            type.getQualifiedName(),
            String.join(", ", lostBridges),
            unknownProviders,
            ruleInfo.getRuleName(),
            String.join(", ", missingTypes));
      }
      String generatedNames = String.join(", ", generated);
      return String.format(
          "Source-only ABI generation cannot compute bridge methods of %s, because it lacks types"
              + " that decide them: an annotation processor that does not affect the ABI"
              + " generates %s in this compilation, and source-only ABI generation does not run"
              + " it%s.\n"
              + "Bridge methods: %s\n"
              + "%s"
              + "Declare that processor as affecting the ABI, or keep %s out of the supertypes and"
              + " bridged method signatures of %s%s.\n"
              + "KOSABI_JASABI_MISSING_SUPERTYPES: %s",
          type.getQualifiedName(),
          generatedNames,
          provided.isEmpty()
              ? ""
              : String.format("; the reduced classpath lacks %s", String.join(", ", provided)),
          String.join(", ", lostBridges),
          unknownProviders,
          generatedNames,
          type.getQualifiedName(),
          provided.isEmpty()
              ? ""
              : String.format(
                  ", and add the providers of %s to source_only_abi_deps in %s",
                  String.join(", ", provided), ruleInfo.getRuleName()),
          String.join(", ", missingTypes));
    }

    /**
     * Whether the class {@code qualifiedName} names, or a class enclosing it, is one an annotation
     * processor that does not affect the ABI generates in this compilation.
     */
    private boolean isNamedFromNonAbiProcessor(String qualifiedName) {
      for (int dot = qualifiedName.indexOf('.');
          dot != -1;
          dot = qualifiedName.indexOf('.', dot + 1)) {
        if (typesFromNonAbiProcessors.contains(qualifiedName.substring(0, dot))) {
          return true;
        }
      }
      return typesFromNonAbiProcessors.contains(qualifiedName);
    }

    /**
     * The missing classes a type argument passes to the implementation of {@code bridgeMethod} when
     * through them source-only ABI generation loses that implementation, or an empty set. The
     * implementation's parameters take the type argument where the bridged method declares a type
     * variable ({@link #typeArgumentClasses}). On the reduced classpath javac reads a missing class
     * that a source names as an error type, which its same-type test takes for any type ({@link
     * #isMissingWildcard}).
     *
     * <p>The clause models a subset of the decision and is silent for a bridge whose decision
     * involves anything outside it ({@link #unmodelledConstruct}), static and generic methods
     * included. Within the subset it compares methods with {@link #matchOnReducedClasspath} and
     * takes the implementation as lost when:
     *
     * <ul>
     *   <li>an earlier method of the implementation's class has the same arguments ({@code
     *       Relation.SAME_ARGUMENTS}), or a later one that names a missing class has a subsignature
     *       of the implementation's, both compared as declared. This follows the source-only ABIs
     *       that source-only ABI generation produces, not a step of javac's member entry: {@code
     *       Check.checkUnique} (JDK 21 lines 4011-4044; JDK 25.0.5.1 lines 4162-4195) enters a
     *       method whose own type is erroneous without comparing it, skips methods flagged {@code
     *       CLASH}, reports methods that differ only in varargs, and enters a method that collides
     *       with an earlier one only by erasure, flagging it {@code CLASH};
     *   <li>a method of the checked class, whatever its access, or a method the checked class
     *       inherits ({@link #isInheritedIn}) from a class between it and the implementation's
     *       class has a subsignature of the implementation's, both read as members of the class
     *       that declares that method ({@code MethodSymbol.overrides}, JDK 21 lines 2141-2171; JDK
     *       25.0.5.1 lines 2150-2180, over the members {@code JavacElements.addMembers} collects,
     *       JDK 21 lines 553-570; JDK 25.0.5.1 lines 566-583). A method of a source class that
     *       javac does not enter ({@link #enteredByJavac}) is no member and does not count.
     * </ul>
     *
     * <p>The type-argument classes are reported when their providers alone break the match ({@code
     * Match.alone}); when the other method's own missing classes decide the match, this clause does
     * not report the bridge. (the cited methods' bytecode is identical in JDK 21 and 25.0.5.1; Buck
     * runs the bundled Temurin 25.0.5.1.)
     */
    private Set<TypeElement> implementationLossClasses(
        TypeElement type, BridgeMethod bridgeMethod, ExecutableType asMember) {
      ExecutableElement implementation = bridgeMethod.from;
      ExecutableElement overridden = bridgeMethod.to;
      TypeElement implementationClass = owner(implementation);
      if (implementation == overridden || !sourceTypes.contains(implementationClass)) {
        return Collections.emptySet();
      }
      Set<TypeElement> typeArguments = typeArgumentClasses(bridgeMethod, asMember);
      if (typeArguments.isEmpty()
          || unmodelledConstruct(type, implementation, overridden) != null) {
        return Collections.emptySet();
      }
      boolean inherited = implementationClass != type;
      boolean lost = false;
      List<ExecutableElement> overloads = overloadsOf(implementationClass, implementation);
      int implementationIndex = overloads.indexOf(implementation);
      for (int i = 0; i < overloads.size(); i++) {
        ExecutableElement overload = overloads.get(i);
        if (overload == implementation) {
          continue;
        }
        if (i < implementationIndex) {
          Match dropping =
              matchOnReducedClasspath(null, implementation, overload, Relation.SAME_ARGUMENTS);
          if (dropping != null) {
            lost |= decidedBy(dropping, typeArguments);
            continue;
          }
        }
        if ((inherited && (i < implementationIndex || !isInheritedIn(elements, overload, type)))
            || !signatureMentionsMissingClass(overload)) {
          continue;
        }
        lost |=
            decidedBy(
                matchOnReducedClasspath(null, implementation, overload, Relation.SUBSIGNATURE),
                typeArguments);
      }
      for (TypeElement below = type;
          below != null && below != implementationClass;
          below = superclassOf(below)) {
        List<ExecutableElement> members =
            sourceTypes.contains(below)
                ? enteredByJavac(below, implementation)
                : overloadsOf(below, implementation);
        for (ExecutableElement method : members) {
          // isInheritedIn is true for a method of the checked class itself; the first test states
          // that its methods always count.
          if (below != type && !isInheritedIn(elements, method, type)) {
            continue;
          }
          lost |=
              decidedBy(
                  matchOnReducedClasspath(below, implementation, method, Relation.SUBSIGNATURE),
                  typeArguments);
        }
      }
      return lost ? typeArguments : Collections.emptySet();
    }

    /** Whether the providers of {@code typeArguments} alone break {@code match}. */
    private static boolean decidedBy(@Nullable Match match, Set<TypeElement> typeArguments) {
      return match != null && !Collections.disjoint(match.alone, typeArguments);
    }

    /**
     * The first construct in the decision on the bridge from {@code implementation} to {@code
     * overridden} that {@link #implementationLossClasses} does not model, or null. The decision
     * reads the implementation, the bridged method, and every method with their name and arity,
     * abstract, default or static, in the checked class and each of its supertypes: the classes
     * between, the class files that source-only ABI generation falls back to, and every interface
     * they implement. Each method's parameter types are read as declared and as members of the
     * checked class, with the bounds of the type variables they use. Not modelled:
     *
     * <ul>
     *   <li>a static method: how javac enters it and whether it hides the implementation;
     *   <li>a generic method: javac compares methods with type parameters by their bounds and, for
     *       a subsignature, never through the erasure of one generic method against another ({@code
     *       HasSameArgs.visitForAll}, JDK 21 lines 3286-3291; JDK 25.0.5.1 lines 3307-3312);
     *   <li>an array, varargs included: source-only ABI generation lets a method whose missing
     *       class faces an array stand in for a dropped implementation ({@code
     *       ElementsExtendedImpl.standsInForDroppedOverload}, which checks neither access nor
     *       return type: its caller first requires the method to override the bridged method with
     *       an eligible return type), and the bridge takes the access of the method it selects;
     *   <li>a raw type, which javac matches against a parameterized type by erasure in one
     *       direction only ({@code Types.isSubSignature}); how source-only ABI generation then
     *       selects the implementation is not modelled;
     *   <li>a wildcard, a missing class inside a parameterized type, or a missing class in the
     *       bound of a type variable: {@link #sameType} treats such a missing class as itself,
     *       where javac's error type is the same as any type at any depth;
     *   <li>a type variable bounded by an intersection: javac compares the interfaces of an
     *       intersection as a set ({@code Types.isSameTypeVisitor.visitClassType}, lines 1396-1424
     *       in JDK 21 and 25.0.5.1);
     *   <li>an implementation that a class-file superclass could supply ({@link
     *       #classFileImplementation}): source-only ABI generation searches class files only when
     *       no method of the checked class's members is taken as the implementation or left
     *       undecided ({@code ElementsExtendedImpl.findHiddenImplementation}), and the bridge then
     *       takes the access of the method found.
     * </ul>
     */
    @Nullable
    private String unmodelledConstruct(
        TypeElement type, ExecutableElement implementation, ExecutableElement overridden) {
      List<ExecutableElement> decision = new ArrayList<>();
      decision.add(implementation);
      decision.add(overridden);
      Deque<TypeElement> supertypes = new ArrayDeque<>();
      Set<TypeElement> visited = new HashSet<>();
      supertypes.add(type);
      while (!supertypes.isEmpty()) {
        TypeElement current = supertypes.pop();
        if (!visited.add(current)) {
          continue;
        }
        decision.addAll(overloadsOf(current, implementation));
        TypeElement superclass = superclassOf(current);
        if (superclass != null) {
          supertypes.add(superclass);
        }
        for (TypeMirror superinterface : current.getInterfaces()) {
          if (superinterface.getKind() == TypeKind.DECLARED) {
            supertypes.add((TypeElement) ((DeclaredType) superinterface).asElement());
          }
        }
      }
      for (ExecutableElement method : decision) {
        if (method.getModifiers().contains(Modifier.STATIC)) {
          return "static method";
        }
        if (!method.getTypeParameters().isEmpty()) {
          return "generic method";
        }
        List<TypeMirror> parameterTypes =
            new ArrayList<>(executable(method.asType()).getParameterTypes());
        parameterTypes.addAll(memberType(type, method).getParameterTypes());
        for (TypeMirror parameterType : parameterTypes) {
          String construct = unmodelledConstruct(parameterType, false, new HashSet<>());
          if (construct != null) {
            return construct;
          }
        }
      }
      return classFileImplementation(type, overridden) != null ? "class-file implementation" : null;
    }

    /**
     * The construct of {@code type} that the clause does not model, as listed above, or null.
     * {@code nested} tells whether {@code type} sits inside a parameterized type or a bound; {@code
     * variables} holds the type variables whose bounds are being read, so a bound that refers to
     * its own variable ends the walk.
     */
    @Nullable
    private String unmodelledConstruct(TypeMirror type, boolean nested, Set<Element> variables) {
      switch (type.getKind()) {
        case ARRAY:
          return "array";
        case WILDCARD:
          return "wildcard";
        case TYPEVAR:
          TypeVariable variable = (TypeVariable) type;
          if (!variables.add(variable.asElement())) {
            return null;
          }
          TypeMirror bound = variable.getUpperBound();
          return bound.getKind() == TypeKind.INTERSECTION
              ? "intersection bound"
              : unmodelledConstruct(bound, true, variables);
        case DECLARED:
          DeclaredType declared = (DeclaredType) type;
          TypeElement element = (TypeElement) declared.asElement();
          if (nested && isMissing(element)) {
            return "missing class in a type argument or bound";
          }
          if (!element.getTypeParameters().isEmpty() && declared.getTypeArguments().isEmpty()) {
            return "raw type";
          }
          for (TypeMirror argument : declared.getTypeArguments()) {
            String construct = unmodelledConstruct(argument, true, variables);
            if (construct != null) {
              return construct;
            }
          }
          TypeMirror enclosing = declared.getEnclosingType();
          return enclosing.getKind() == TypeKind.DECLARED
              ? unmodelledConstruct(enclosing, nested, variables)
              : null;
        // $CASES-OMITTED$
        default:
          return null;
      }
    }

    /**
     * The missing classes a type argument passes to the parameters of the bridged method: those its
     * parameters as a member of the class name where the bridged method declares a type variable,
     * through every supertype in between.
     */
    private Set<TypeElement> typeArgumentClasses(
        BridgeMethod bridgeMethod, ExecutableType asMember) {
      Set<TypeElement> result = new HashSet<>();
      List<? extends TypeMirror> declared =
          executable(bridgeMethod.to.asType()).getParameterTypes();
      List<? extends TypeMirror> substituted = asMember.getParameterTypes();
      for (int i = 0; i < declared.size() && i < substituted.size(); i++) {
        TypeMirror parameter = declared.get(i);
        while (parameter.getKind() == TypeKind.ARRAY) {
          parameter = ((ArrayType) parameter).getComponentType();
        }
        if (parameter.getKind() == TypeKind.TYPEVAR) {
          TypeElement erased = erasedClass(substituted.get(i));
          if (erased != null && isMissing(erased)) {
            result.add(erased);
          }
        }
      }
      return result;
    }

    /**
     * Whether javac, compiling against the reduced classpath, takes {@code type} for any type
     * there: a class missing from the reduced classpath that a source of this compilation names.
     * javac has only an error type for it, which matches every type
     * (Types.isSameTypeVisitor.visitErrorType, line 1480 in JDK 21 and 25.0.5.1). A class file
     * names a missing class by its binary name, a class type whose completion fails, which matches
     * only itself.
     */
    private boolean isMissingWildcard(TypeMirror type, boolean sourceDeclared) {
      return sourceDeclared && isMissingClass(type);
    }

    /** How {@link #matchOnReducedClasspath} relates two methods' parameters. */
    private enum Relation {
      /**
       * The same parameter types ({@code Types.hasSameArgs}, for methods without type parameters).
       */
      SAME_ARGUMENTS,
      /**
       * The other method's type is a subsignature of the method's ({@code
       * Types.isSubSignature(other, method)}), as an overriding or a hiding method's must be.
       */
      SUBSIGNATURE,
    }

    /**
     * How two methods match on the reduced classpath: the missing classes at the positions where
     * they differ.
     */
    private static final class Match {
      final Set<TypeElement> missing = new HashSet<>();

      /**
       * The missing classes at positions where the other method names none: with their providers
       * alone, the two methods no longer match.
       */
      final Set<TypeElement> alone = new HashSet<>();
    }

    /**
     * How two methods without type parameters match on the reduced classpath, where a parameter
     * that is a missing class a source names matches any type and one that a class file names
     * matches only itself ({@link #isMissingWildcard}). They match when, at every position that is
     * not such a missing class, their parameter types are the same ({@link #sameType}) or, for
     * {@code Relation.SUBSIGNATURE}, those of {@code other} are the erasures of {@code method}'s
     * (Types.isSubSignature, JDK 21 line 2802; JDK 25.0.5.1 line 2823). The types are read as
     * declared or, with {@code memberOf}, as members of that class. Returns null when the methods
     * do not match, or when they match without a missing class. The caller has ruled out generic
     * methods, arrays, wildcards and missing classes inside parameterized types ({@link
     * #unmodelledConstruct}). (the cited methods' bytecode is identical in JDK 21 and 25.0.5.1;
     * Buck runs the bundled Temurin 25.0.5.1.)
     */
    @Nullable
    private Match matchOnReducedClasspath(
        @Nullable TypeElement memberOf,
        ExecutableElement method,
        ExecutableElement other,
        Relation relation) {
      ExecutableType methodType =
          memberOf == null ? executable(method.asType()) : memberType(memberOf, method);
      ExecutableType otherType =
          memberOf == null ? executable(other.asType()) : memberType(memberOf, other);
      boolean methodInSource = sourceTypes.contains(owner(method));
      boolean otherInSource = sourceTypes.contains(owner(other));
      List<? extends TypeMirror> parameters = methodType.getParameterTypes();
      List<? extends TypeMirror> otherParameters = otherType.getParameterTypes();
      if (parameters.size() != otherParameters.size()) {
        return null;
      }
      Match match = new Match();
      boolean same = true;
      boolean otherErasures = true;
      for (int i = 0; i < parameters.size(); i++) {
        TypeMirror parameter = parameters.get(i);
        TypeMirror otherParameter = otherParameters.get(i);
        TypeElement missingClass = missingClass(parameter, methodInSource);
        TypeElement otherMissingClass = missingClass(otherParameter, otherInSource);
        if (missingClass == null && otherMissingClass == null) {
          same &= sameType(parameter, otherParameter);
          otherErasures &= sameType(types.erasure(parameter), otherParameter);
          continue;
        }
        if (namesClass(otherParameter, missingClass) || namesClass(parameter, otherMissingClass)) {
          // A class both methods name matches whether or not it is on the reduced classpath.
          continue;
        }
        if (missingClass != null) {
          match.missing.add(missingClass);
          if (otherMissingClass == null) {
            match.alone.add(missingClass);
          }
        }
        if (otherMissingClass != null) {
          match.missing.add(otherMissingClass);
          if (missingClass == null) {
            match.alone.add(otherMissingClass);
          }
        }
      }
      boolean related;
      switch (relation) {
        case SAME_ARGUMENTS:
          related = same;
          break;
        case SUBSIGNATURE:
          related = same || otherErasures;
          break;
        default:
          throw new AssertionError(relation);
      }
      return related && !match.missing.isEmpty() ? match : null;
    }

    /**
     * Whether two types are the same: declared types of one class with the same type arguments and
     * enclosing types, the same type variable, and anything else by {@code Types.isSameType}. This
     * is its own recursion, not javac's {@code Types.isSameTypeVisitor} (lines 1351-1480 in JDK 21
     * and 25.0.5.1), which takes an error type for any type at any depth: here a missing class is
     * the class itself.
     */
    private boolean sameType(TypeMirror type, TypeMirror other) {
      if (type.getKind() != other.getKind()) {
        return false;
      }
      switch (type.getKind()) {
        case DECLARED:
          DeclaredType declared = (DeclaredType) type;
          DeclaredType otherDeclared = (DeclaredType) other;
          if (!declared.asElement().equals(otherDeclared.asElement())) {
            return false;
          }
          List<? extends TypeMirror> arguments = declared.getTypeArguments();
          List<? extends TypeMirror> otherArguments = otherDeclared.getTypeArguments();
          if (arguments.size() != otherArguments.size()) {
            return false;
          }
          for (int i = 0; i < arguments.size(); i++) {
            if (!sameType(arguments.get(i), otherArguments.get(i))) {
              return false;
            }
          }
          TypeMirror enclosing = declared.getEnclosingType();
          return enclosing.getKind() != TypeKind.DECLARED
              || sameType(enclosing, otherDeclared.getEnclosingType());
        case TYPEVAR:
          return ((TypeVariable) type).asElement().equals(((TypeVariable) other).asElement());
        // $CASES-OMITTED$
        default:
          return types.isSameType(type, other);
      }
    }

    /**
     * The class that javac reads as an error type on the reduced classpath at this position of a
     * method declared in a source of this compilation ({@code sourceDeclared}) or in a class file,
     * or null.
     */
    @Nullable
    private TypeElement missingClass(TypeMirror type, boolean sourceDeclared) {
      return isMissingWildcard(type, sourceDeclared)
          ? (TypeElement) ((DeclaredType) type).asElement()
          : null;
    }

    private static boolean namesClass(TypeMirror type, @Nullable TypeElement element) {
      return element != null
          && type.getKind() == TypeKind.DECLARED
          && ((DeclaredType) type).asElement().equals(element);
    }

    /**
     * Whether javac reads the method's type as erroneous on the reduced classpath, which makes it
     * enter the method whatever it matches.
     */
    private boolean signatureMentionsMissingClass(ExecutableElement method) {
      ExecutableType type = executable(method.asType());
      if (mentionsMissingClass(type.getReturnType())) {
        return true;
      }
      for (TypeMirror parameter : type.getParameterTypes()) {
        if (mentionsMissingClass(parameter)) {
          return true;
        }
      }
      return false;
    }

    private boolean mentionsMissingClass(TypeMirror type) {
      switch (type.getKind()) {
        case ARRAY:
          return mentionsMissingClass(((ArrayType) type).getComponentType());
        case WILDCARD:
          WildcardType wildcard = (WildcardType) type;
          TypeMirror bound =
              wildcard.getExtendsBound() != null
                  ? wildcard.getExtendsBound()
                  : wildcard.getSuperBound();
          return bound != null && mentionsMissingClass(bound);
        case DECLARED:
          DeclaredType declared = (DeclaredType) type;
          if (isMissing((TypeElement) declared.asElement())) {
            return true;
          }
          for (TypeMirror argument : declared.getTypeArguments()) {
            if (mentionsMissingClass(argument)) {
              return true;
            }
          }
          TypeMirror enclosing = declared.getEnclosingType();
          return enclosing.getKind() == TypeKind.DECLARED && mentionsMissingClass(enclosing);
        // $CASES-OMITTED$
        default:
          return false;
      }
    }

    /** The methods of {@code type} with the name and arity of {@code method}, in source order. */
    private static List<ExecutableElement> overloadsOf(TypeElement type, ExecutableElement method) {
      List<ExecutableElement> result = new ArrayList<>();
      for (ExecutableElement candidate : ElementFilter.methodsIn(type.getEnclosedElements())) {
        if (candidate.getSimpleName().contentEquals(method.getSimpleName())
            && candidate.getParameters().size() == method.getParameters().size()) {
          result.add(candidate);
        }
      }
      return result;
    }

    private ExecutableType memberType(TypeElement type, ExecutableElement method) {
      try {
        return executable(types.asMemberOf((DeclaredType) type.asType(), method));
      } catch (IllegalArgumentException e) {
        return executable(method.asType());
      }
    }

    /**
     * A method of a class-file superclass of {@code type} that source-only ABI generation could
     * take as the implementation of {@code overridden} ({@code
     * ElementsExtendedImpl.findHiddenImplementation}, which reads class-file superclasses only), or
     * null: the bridged method is abstract or a default method; the method is not abstract, the
     * checked class inherits it ({@link #isInheritedIn}), its type as a member of the checked class
     * is a subsignature of the bridged method's ({@code Types.isSubSignature}), and its return type
     * passes {@link #returnTypeSubstitutable}; its class is not a subtype of the bridged method's
     * class, which would have its own bridge. A missing class both name is one class in this
     * compilation. Static methods never get here: the clause is silent when one has the bridged
     * method's name and arity. Unlike source-only ABI generation, this searches whether or not a
     * method of the checked class's members was taken as the implementation or left undecided.
     */
    @Nullable
    private ExecutableElement classFileImplementation(
        TypeElement type, ExecutableElement overridden) {
      Set<Modifier> overriddenModifiers = overridden.getModifiers();
      if (!overriddenModifiers.contains(Modifier.ABSTRACT)
          && !overriddenModifiers.contains(Modifier.DEFAULT)) {
        return null;
      }
      TypeMirror erasedOverriddenOwner = types.erasure(owner(overridden).asType());
      ExecutableType overriddenType = memberType(type, overridden);
      for (TypeElement current = superclassOf(type);
          current != null;
          current = superclassOf(current)) {
        if (sourceTypes.contains(current)
            || types.isSubtype(types.erasure(current.asType()), erasedOverriddenOwner)) {
          continue;
        }
        for (ExecutableElement candidate : overloadsOf(current, overridden)) {
          if (candidate.getModifiers().contains(Modifier.ABSTRACT)
              || !isInheritedIn(elements, candidate, type)
              || !types.isSubsignature(memberType(type, candidate), overriddenType)
              || !returnTypeSubstitutable(candidate, overridden)) {
            continue;
          }
          return candidate;
        }
      }
      return null;
    }

    /**
     * Whether source-only ABI generation accepts {@code candidate}'s return type for an
     * implementation of {@code overridden}, as {@code ElementsExtendedImpl.returnTypeSubstitutable}
     * does (fbcode/buck2/prelude/toolchains/android/src/com/facebook/buck/jvm/java/plugin/adapter/
     * ElementsExtendedImpl.java, lines 537-554 at master {@code 58e07303ab77}): {@code void} only
     * for {@code void}, a primitive only for the same primitive, and any reference type for any
     * reference type.
     */
    private static boolean returnTypeSubstitutable(
        ExecutableElement candidate, ExecutableElement overridden) {
      if (candidate == overridden) {
        return true;
      }
      TypeMirror candidateReturn = ((ExecutableType) candidate.asType()).getReturnType();
      TypeMirror overriddenReturn = overridden.getReturnType();
      boolean candidateVoid = candidateReturn.getKind() == TypeKind.VOID;
      boolean overriddenVoid = overriddenReturn.getKind() == TypeKind.VOID;
      if (candidateVoid || overriddenVoid) {
        return candidateVoid == overriddenVoid;
      }
      if (candidateReturn.getKind().isPrimitive() || overriddenReturn.getKind().isPrimitive()) {
        return candidateReturn.getKind() == overriddenReturn.getKind();
      }
      return true;
    }

    private boolean isMissingClass(TypeMirror type) {
      return type.getKind() == TypeKind.DECLARED
          && isMissing((TypeElement) ((DeclaredType) type).asElement());
    }

    /**
     * The missing classes that decide a lost bridge, and whether this check could not find
     * providers that restore it.
     */
    private static final class DecidingClasses {
      final Set<TypeElement> classes = new HashSet<>();
      boolean providersUnknown;
    }

    /**
     * The classes off the reduced classpath through which a same-name method takes {@code
     * bridgeMethod} away from source-only ABI generation. javac reads a class missing from the
     * reduced classpath that a source names as a type equal to any other, so such a method can
     * match the method that implements or declares the bridged one ({@link #relate}):
     *
     * <ul>
     *   <li>{@link #implementationLoss} simulates how source-only ABI generation takes the
     *       implementation and names the fewest missing classes whose providers restore the bridge;
     *   <li>a source type does not get the bridged method itself when javac does not enter it there
     *       ({@link #enteredByJavac}), and the fewest missing classes whose providers make javac
     *       enter it are named;
     *   <li>a matching static method of the class or of a source superclass hides the bridged
     *       method.
     * </ul>
     */
    private DecidingClasses classesOfDecidingOverloads(
        TypeElement type, BridgeMethod bridgeMethod, ExecutableType asMember) {
      DecidingClasses deciding = new DecidingClasses();
      Set<TypeElement> result = deciding.classes;
      ExecutableElement implementation = bridgeMethod.from;
      ExecutableElement overridden = bridgeMethod.to;
      implementationLoss(type, implementation, overridden, asMember, deciding);
      TypeElement overriddenOwner = owner(overridden);
      if (sourceTypes.contains(overriddenOwner) && !enteredInOwner(overridden)) {
        List<TypeElement> involved =
            new ArrayList<>(entryMissingClasses(overriddenOwner, overridden));
        involved.sort(
            (a, b) -> a.getQualifiedName().toString().compareTo(b.getQualifiedName().toString()));
        Set<TypeElement> restoring =
            restoringClasses(involved, assumed -> enteredInOwnerWith(assumed, overridden));
        if (restoring == null) {
          deciding.providersUnknown = true;
          result.addAll(involved);
        } else {
          result.addAll(restoring);
        }
      }
      TypeMirror erasedOverriddenOwner = types.erasure(overriddenOwner.asType());
      // In a mixed module javac reads the module's Kotlin classes as class files, so a source
      // superclass can sit above one; only the class and source superclasses hide on the reduced
      // classpath.
      for (TypeElement superclass = type;
          superclass != null
              && types.isSubtype(types.erasure(superclass.asType()), erasedOverriddenOwner);
          superclass = superclassOf(superclass)) {
        if (!sourceTypes.contains(superclass)) {
          continue;
        }
        for (ExecutableElement method : overloadsOf(superclass, overridden)) {
          if (method.getModifiers().contains(Modifier.STATIC)) {
            Match match = relate(null, overridden, method, Relation.SUBSIGNATURE);
            if (match != null) {
              result.addAll(match.missing);
            }
          }
        }
      }
      return deciding;
    }

    /**
     * How {@code other} matches {@code method} on the reduced classpath, as javac relates them
     * ({@code Types.hasSameArgs}, strict, and {@code Types.isSubSignature}): the missing classes at
     * the positions where they differ, or null when they do not match or match without one. Two
     * methods have the same arguments when both or neither declare type parameters, generic ones as
     * many with the same bounds, reading {@code method}'s type variables as {@code other}'s ({@code
     * Types.HasSameArgs.visitForAll}), and the same parameters ({@link #sameOnReducedClasspath});
     * for {@code Relation.SUBSIGNATURE}, {@code other} without type parameters also matches the
     * erasure of {@code method}'s. The types are read as declared or, with {@code memberOf}, as
     * members of that class. Whether a source names a missing class is decided by the method's
     * owner, as {@link #matchOnReducedClasspath} decides it: a class that a source substitutes into
     * a class-file method read as a member counts as named by the class file, matching only itself
     * where javac sees an error type, so such a pair can be missed.
     */
    @Nullable
    private Match relate(
        @Nullable TypeElement memberOf,
        ExecutableElement method,
        ExecutableElement other,
        Relation relation) {
      ExecutableType methodType =
          memberOf == null ? executable(method.asType()) : memberType(memberOf, method);
      ExecutableType otherType =
          memberOf == null ? executable(other.asType()) : memberType(memberOf, other);
      boolean methodInSource = sourceTypes.contains(owner(method));
      boolean otherInSource = sourceTypes.contains(owner(other));
      boolean methodGeneric = !method.getTypeParameters().isEmpty();
      boolean otherGeneric = !other.getTypeParameters().isEmpty();
      if (methodGeneric == otherGeneric) {
        Match same = new Match();
        Map<Element, Element> renaming =
            methodGeneric
                ? sameBoundsRenaming(method, methodInSource, other, otherInSource, same)
                : Collections.emptyMap();
        if (renaming != null
            && sameParameters(
                methodType.getParameterTypes(),
                methodInSource,
                otherType.getParameterTypes(),
                otherInSource,
                renaming,
                same)
            && !same.missing.isEmpty()) {
          return same;
        }
      }
      if (relation != Relation.SUBSIGNATURE || otherGeneric) {
        return null;
      }
      List<TypeMirror> erased = new ArrayList<>();
      for (TypeMirror parameter : methodType.getParameterTypes()) {
        erased.add(types.erasure(parameter));
      }
      Match match = new Match();
      return sameParameters(
                  erased,
                  methodInSource,
                  otherType.getParameterTypes(),
                  otherInSource,
                  Collections.emptyMap(),
                  match)
              && !match.missing.isEmpty()
          ? match
          : null;
    }

    /**
     * The renaming of {@code method}'s type variables to {@code other}'s when they are as many and
     * have the same bounds ({@code Types.hasSameBounds}, {@link #sameUpperBounds}), or null; adds
     * the missing classes through which bounds match to {@code match}.
     */
    @Nullable
    private Map<Element, Element> sameBoundsRenaming(
        ExecutableElement method,
        boolean methodInSource,
        ExecutableElement other,
        boolean otherInSource,
        Match match) {
      List<? extends TypeParameterElement> parameters = method.getTypeParameters();
      List<? extends TypeParameterElement> otherParameters = other.getTypeParameters();
      if (parameters.size() != otherParameters.size()) {
        return null;
      }
      Map<Element, Element> renaming = new HashMap<>();
      for (int i = 0; i < parameters.size(); i++) {
        renaming.put(parameters.get(i), otherParameters.get(i));
      }
      for (int i = 0; i < parameters.size(); i++) {
        if (!sameUpperBounds(
            parameters.get(i).getBounds(),
            methodInSource,
            otherParameters.get(i).getBounds(),
            otherInSource,
            renaming,
            match)) {
          return null;
        }
      }
      return renaming;
    }

    private boolean sameParameters(
        List<? extends TypeMirror> parameters,
        boolean methodInSource,
        List<? extends TypeMirror> otherParameters,
        boolean otherInSource,
        Map<Element, Element> renaming,
        Match match) {
      if (parameters.size() != otherParameters.size()) {
        return false;
      }
      for (int i = 0; i < parameters.size(); i++) {
        if (!sameOnReducedClasspath(
            parameters.get(i),
            methodInSource,
            otherParameters.get(i),
            otherInSource,
            renaming,
            match)) {
          return false;
        }
      }
      return true;
    }

    /**
     * Whether javac reads two types as the same on the reduced classpath; adds the missing classes
     * through which they are to {@code match}. A class missing from the reduced classpath that a
     * source of this compilation names, at any depth, is javac's error type, the same as any type
     * ({@code Types.isSameTypeVisitor.visitErrorType}); one that a class file names is the class
     * itself, and a class both types name is the same either way. Otherwise declared types of one
     * class with the same type arguments and enclosing types, arrays of the same component type,
     * type variables that {@code renaming} maps to each other or that are one, wildcards with the
     * same bounds, and anything else by {@code Types.isSameType}.
     */
    private boolean sameOnReducedClasspath(
        TypeMirror type,
        boolean typeInSource,
        TypeMirror other,
        boolean otherInSource,
        Map<Element, Element> renaming,
        Match match) {
      TypeElement missingClass = missingClass(type, typeInSource);
      TypeElement otherMissingClass = missingClass(other, otherInSource);
      if (missingClass != null || otherMissingClass != null) {
        if (namesClass(other, missingClass) || namesClass(type, otherMissingClass)) {
          return true;
        }
        if (missingClass != null) {
          match.missing.add(missingClass);
          if (otherMissingClass == null) {
            match.alone.add(missingClass);
          }
        }
        if (otherMissingClass != null) {
          match.missing.add(otherMissingClass);
          if (missingClass == null) {
            match.alone.add(otherMissingClass);
          }
        }
        return true;
      }
      if (type.getKind() != other.getKind()) {
        return false;
      }
      switch (type.getKind()) {
        case ARRAY:
          return sameOnReducedClasspath(
              ((ArrayType) type).getComponentType(),
              typeInSource,
              ((ArrayType) other).getComponentType(),
              otherInSource,
              renaming,
              match);
        case DECLARED:
          DeclaredType declared = (DeclaredType) type;
          DeclaredType otherDeclared = (DeclaredType) other;
          if (!declared.asElement().equals(otherDeclared.asElement())) {
            return false;
          }
          List<? extends TypeMirror> arguments = declared.getTypeArguments();
          List<? extends TypeMirror> otherArguments = otherDeclared.getTypeArguments();
          if (arguments.size() != otherArguments.size()) {
            return false;
          }
          for (int i = 0; i < arguments.size(); i++) {
            if (!sameOnReducedClasspath(
                arguments.get(i),
                typeInSource,
                otherArguments.get(i),
                otherInSource,
                renaming,
                match)) {
              return false;
            }
          }
          TypeMirror enclosing = declared.getEnclosingType();
          return enclosing.getKind() != TypeKind.DECLARED
              || sameOnReducedClasspath(
                  enclosing,
                  typeInSource,
                  otherDeclared.getEnclosingType(),
                  otherInSource,
                  renaming,
                  match);
        case TYPEVAR:
          Element variable = ((TypeVariable) type).asElement();
          return renaming
              .getOrDefault(variable, variable)
              .equals(((TypeVariable) other).asElement());
        case WILDCARD:
          WildcardType wildcard = (WildcardType) type;
          WildcardType otherWildcard = (WildcardType) other;
          return sameBound(
                  extendsBound(wildcard),
                  typeInSource,
                  extendsBound(otherWildcard),
                  otherInSource,
                  renaming,
                  match)
              && sameBound(
                  wildcard.getSuperBound(),
                  typeInSource,
                  otherWildcard.getSuperBound(),
                  otherInSource,
                  renaming,
                  match);
        // $CASES-OMITTED$
        default:
          return types.isSameType(type, other);
      }
    }

    /**
     * The upper bound javac reads for a wildcard: its extends bound, {@code Object} for an
     * unbounded wildcard ({@code Types.isSameTypeVisitor.visitWildcardType} takes {@code ?} for
     * {@code ? extends Object}), or null for a super-bounded one.
     */
    @Nullable
    private TypeMirror extendsBound(WildcardType wildcard) {
      if (wildcard.getExtendsBound() != null || wildcard.getSuperBound() != null) {
        return wildcard.getExtendsBound();
      }
      TypeElement object = elements.getTypeElement("java.lang.Object");
      return object == null ? null : object.asType();
    }

    private boolean sameBound(
        @Nullable TypeMirror bound,
        boolean boundInSource,
        @Nullable TypeMirror otherBound,
        boolean otherInSource,
        Map<Element, Element> renaming,
        Match match) {
      return bound == null
          ? otherBound == null
          : otherBound != null
              && sameOnReducedClasspath(
                  bound, boundInSource, otherBound, otherInSource, renaming, match);
    }

    /**
     * Adds to {@code deciding} the missing classes whose providers make source-only ABI generation
     * give {@code type} the bridge to {@code overridden} that javac gives it from {@code
     * implementation}, when it does not already ({@link #keepsImplementation}), found by simulating
     * with candidate providers on the reduced classpath ({@link #restoringClasses}). When no set of
     * them is found that restores the bridge, every missing class involved is added and the bridge
     * is marked as one whose providers are not known, so that it is still reported.
     */
    private void implementationLoss(
        TypeElement type,
        ExecutableElement implementation,
        ExecutableElement overridden,
        ExecutableType asMember,
        DecidingClasses deciding) {
      if (!hasSameNameSiblings(type, implementation, overridden)
          || keepsImplementation(type, implementation, overridden, asMember)) {
        return;
      }
      List<TypeElement> involved =
          new ArrayList<>(involvedMissingClasses(type, implementation, overridden, asMember));
      involved.sort(
          (a, b) -> a.getQualifiedName().toString().compareTo(b.getQualifiedName().toString()));
      Set<TypeElement> restoring =
          restoringClasses(
              involved,
              assumed ->
                  keepsImplementationWith(assumed, type, implementation, overridden, asMember));
      if (restoring == null) {
        // No known shape reaches this: the simulation keeps the bridge once every missing class
        // involved resolves. restoringClasses's unit tests cover it.
        deciding.providersUnknown = true;
        deciding.classes.addAll(involved);
      } else {
        deciding.classes.addAll(restoring);
      }
    }

    /**
     * Whether {@link #keepsImplementation} holds once the providers of {@code assumed} are on the
     * reduced classpath.
     */
    private boolean keepsImplementationWith(
        List<TypeElement> assumed,
        TypeElement type,
        ExecutableElement implementation,
        ExecutableElement overridden,
        ExecutableType asMember) {
      assumedProvided.addAll(assumed);
      try {
        return keepsImplementation(type, implementation, overridden, asMember);
      } finally {
        assumedProvided.removeAll(assumed);
      }
    }

    /**
     * Whether {@code type} or a superclass declares a method with the name and arity of {@code
     * overridden} other than {@code implementation} and {@code overridden}; without one, the
     * reduced classpath changes nothing this check decides.
     */
    private boolean hasSameNameSiblings(
        TypeElement type, ExecutableElement implementation, ExecutableElement overridden) {
      for (TypeElement current = type; current != null; current = superclassOf(current)) {
        for (ExecutableElement method : overloadsOf(current, overridden)) {
          if (method != implementation && method != overridden) {
            return true;
          }
        }
      }
      return false;
    }

    /**
     * Whether source-only ABI generation writes the bridge to {@code overridden} as javac does: it
     * takes a method with the access of javac's {@code implementation}, which the bridge takes
     * ({@link #simulatedImplementation}), needs a bridge to it ({@link #bridgeWritten}), and no
     * class-file superclass that carries a bridge with the bridged descriptor declares or inherits
     * that method ({@code ElementsExtendedImpl.getBinaryImplementationOwner}: the virtual machine
     * reaches it through that bridge, so none is written); for an access bridge, it takes the
     * bridged method itself.
     */
    private boolean keepsImplementation(
        TypeElement type,
        ExecutableElement implementation,
        ExecutableElement overridden,
        ExecutableType asMember) {
      ExecutableElement taken = simulatedImplementation(type, overridden, asMember);
      if (implementation == overridden) {
        return taken == overridden;
      }
      if (taken == null
          || accessLevel(taken) != accessLevel(implementation)
          || !bridgeWritten(type, overridden, taken)) {
        return false;
      }
      TypeElement carrier = bridgeCarrier(type, overridden);
      return carrier == null
          || !types.isSubtype(
              types.erasure(carrier.asType()), types.erasure(owner(taken).asType()));
    }

    /**
     * Whether source-only ABI generation writes a bridge to {@code overridden} when it takes {@code
     * taken} as the implementation in {@code type} ({@code BridgeMethods.isBridgeNeeded}, after
     * javac's {@code TransTypes.isBridgeNeeded}): when either method differs from its own erasure
     * as a member of {@code type}, or their erased return types differ; when the bridged method is
     * taken itself, only when it is neither abstract nor a default method and differs from its
     * erasure. Erased types compare as {@code ErasedTypes} compares them on the reduced classpath,
     * a missing class equal only to itself.
     */
    private boolean bridgeWritten(
        TypeElement type, ExecutableElement overridden, ExecutableElement taken) {
      if (taken == overridden) {
        Set<Modifier> modifiers = overridden.getModifiers();
        return !modifiers.contains(Modifier.ABSTRACT)
            && !modifiers.contains(Modifier.DEFAULT)
            && !sameMemberWhenErased(type, overridden);
      }
      return !sameMemberWhenErased(type, overridden)
          || !sameMemberWhenErased(type, taken)
          || !Boolean.TRUE.equals(
              sameErasureOnReducedClasspath(
                  executable(overridden.asType()).getReturnType(),
                  executable(taken.asType()).getReturnType()));
    }

    /**
     * Whether {@code method} as a member of {@code type} has the erased descriptor of its own
     * erasure on the reduced classpath ({@code BridgeMethods.isSameMemberWhenErased}).
     */
    private boolean sameMemberWhenErased(TypeElement type, ExecutableElement method) {
      ExecutableType member = memberType(type, method);
      ExecutableType erased = executable(types.erasure(method.asType()));
      List<? extends TypeMirror> parameters = member.getParameterTypes();
      List<? extends TypeMirror> erasedParameters = erased.getParameterTypes();
      if (parameters.size() != erasedParameters.size()) {
        return false;
      }
      for (int i = 0; i < parameters.size(); i++) {
        if (!Boolean.TRUE.equals(
            sameErasureOnReducedClasspath(parameters.get(i), erasedParameters.get(i)))) {
          return false;
        }
      }
      return Boolean.TRUE.equals(
          sameErasureOnReducedClasspath(member.getReturnType(), erased.getReturnType()));
    }

    /**
     * The nearest class-file superclass of {@code type} that carries a bridge with the erased
     * descriptor of {@code overridden}: one that declares a method overriding it with another
     * erased descriptor, so javac gave that class the bridge, and no method with that descriptor
     * ({@link #declaresErasedDescriptor}). Bridges of source superclasses, and those a class file
     * carries for an inherited implementation, are not modelled.
     */
    @Nullable
    private TypeElement bridgeCarrier(TypeElement type, ExecutableElement overridden) {
      TypeMirror erasedOverriddenOwner = types.erasure(owner(overridden).asType());
      for (TypeElement current = superclassOf(type);
          current != null;
          current = superclassOf(current)) {
        if (sourceTypes.contains(current)
            || !types.isSubtype(types.erasure(current.asType()), erasedOverriddenOwner)) {
          continue;
        }
        if (declaresErasedDescriptor(current, overridden)) {
          continue;
        }
        for (ExecutableElement method : overloadsOf(current, overridden)) {
          Set<Modifier> modifiers = method.getModifiers();
          if (!modifiers.contains(Modifier.STATIC)
              && !modifiers.contains(Modifier.PRIVATE)
              && elements.overrides(method, overridden, current)) {
            return current;
          }
        }
      }
      return null;
    }

    /**
     * Whether {@code owner} declares a method with the name and erased descriptor of {@code
     * method}. A class file holds one method per name and descriptor, so such a class carries no
     * bridge with that descriptor. A Kotlin class can declare two methods that differ only in their
     * return type, such as a property getter next to an override, and javac enters both from its
     * class file. A static or private method counts too: whatever its modifiers, it is the only
     * method of the class with that name and descriptor, so the class has no bridge with it either.
     */
    private boolean declaresErasedDescriptor(TypeElement owner, ExecutableElement method) {
      ExecutableType erased = executable(types.erasure(method.asType()));
      for (ExecutableElement declared : overloadsOf(owner, method)) {
        if (sameErasedDescriptor(executable(types.erasure(declared.asType())), erased)) {
          return true;
        }
      }
      return false;
    }

    private boolean sameErasedDescriptor(ExecutableType type, ExecutableType other) {
      List<? extends TypeMirror> parameters = type.getParameterTypes();
      List<? extends TypeMirror> otherParameters = other.getParameterTypes();
      if (parameters.size() != otherParameters.size()
          || !types.isSameType(
              types.erasure(type.getReturnType()), types.erasure(other.getReturnType()))) {
        return false;
      }
      for (int i = 0; i < parameters.size(); i++) {
        if (!types.isSameType(
            types.erasure(parameters.get(i)), types.erasure(otherParameters.get(i)))) {
          return false;
        }
      }
      return true;
    }

    /**
     * The method source-only ABI generation takes as the implementation of {@code overridden} in
     * {@code type} on the reduced classpath, or null, after {@code
     * ElementsExtendedImpl.getImplementation}. Its candidates are javac's members ({@code
     * JavacElements.getAllMembers}): the methods {@code type} enters ({@link #enteredByJavac}),
     * less the non-private ones another of them overrides, then each superclass's inherited methods
     * that no method seen before overrides, a superclass's later method seen before its earlier
     * ones. They are visited from the farthest class to {@code type}, each in declaration order,
     * and the last one that overrides {@code overridden} as a member of {@code type} ({@link
     * #overridesBridged}) and either has its parameters ({@link #hasTheBridgedParameterTypes}) or
     * stands in for a dropped implementation ({@link #standsIn}) is taken. Without one, a method of
     * a class-file superclass that is no member but overrides with those parameters is taken
     * ({@code ElementsExtendedImpl.findHiddenImplementation}).
     */
    @Nullable
    private ExecutableElement simulatedImplementation(
        TypeElement type, ExecutableElement overridden, ExecutableType asMember) {
      List<TypeElement> chain = new ArrayList<>();
      for (TypeElement current = type; current != null; current = superclassOf(current)) {
        chain.add(current);
      }
      List<ExecutableElement> seen = new ArrayList<>();
      List<List<ExecutableElement>> blocks = new ArrayList<>();
      for (TypeElement current : chain) {
        List<ExecutableElement> entered =
            sourceTypes.contains(current)
                ? enteredByJavac(current, overridden)
                : overloadsOf(current, overridden);
        List<ExecutableElement> block = new ArrayList<>();
        if (current == type) {
          for (ExecutableElement method : entered) {
            if (!knockedOut(method, entered)) {
              block.add(method);
            }
          }
          seen.addAll(entered);
        } else {
          for (int i = entered.size() - 1; i >= 0; i--) {
            ExecutableElement method = entered.get(i);
            if (!isInheritedIn(elements, method, type) || knockedOut(method, seen)) {
              continue;
            }
            block.add(0, method);
            seen.add(method);
          }
        }
        blocks.add(block);
      }
      List<ExecutableElement> visible = new ArrayList<>();
      ExecutableElement taken = null;
      for (int k = blocks.size() - 1; k >= 0; k--) {
        for (ExecutableElement method : blocks.get(k)) {
          visible.add(method);
          if (method == overridden) {
            if (taken == null) {
              taken = method;
            }
            continue;
          }
          if (overridesBridged(type, chain, method, overridden, asMember)
              && returnTypeSubstitutable(method, overridden)
              && (hasTheBridgedParameterTypes(type, method, asMember)
                  || standsIn(owner(method), overridden, asMember))) {
            taken = method;
          }
        }
      }
      if (taken != null) {
        return taken;
      }
      for (TypeElement current : chain.subList(1, chain.size())) {
        if (sourceTypes.contains(current)) {
          continue;
        }
        for (ExecutableElement method : overloadsOf(current, overridden)) {
          if (method != overridden
              && !visible.contains(method)
              && !method.getModifiers().contains(Modifier.ABSTRACT)
              && overridesBridged(type, chain, method, overridden, asMember)
              && returnTypeSubstitutable(method, overridden)
              && hasTheBridgedParameterTypes(type, method, asMember)) {
            return method;
          }
        }
      }
      return null;
    }

    /**
     * Whether a method of {@code riders} other than {@code method} overrides it on the reduced
     * classpath ({@code MethodSymbol.overrides}): {@code method} is not private, and the rider is
     * not static.
     */
    private boolean knockedOut(ExecutableElement method, List<ExecutableElement> riders) {
      if (method.getModifiers().contains(Modifier.PRIVATE)) {
        return false;
      }
      for (ExecutableElement rider : riders) {
        if (rider != method
            && !rider.getModifiers().contains(Modifier.STATIC)
            && isSubsignatureOnReducedClasspath(owner(rider), method, rider)) {
          return true;
        }
      }
      return false;
    }

    /**
     * Whether {@code other}'s type is a subsignature of {@code method}'s on the reduced classpath,
     * both read as members of {@code memberOf} ({@code Types.isSubSignature}).
     */
    private boolean isSubsignatureOnReducedClasspath(
        TypeElement memberOf, ExecutableElement method, ExecutableElement other) {
      return relate(memberOf, method, other, Relation.SUBSIGNATURE) != null
          || types.isSubsignature(memberType(memberOf, other), memberType(memberOf, method));
    }

    /**
     * Whether a static method of a class from {@code type} up to {@code method}'s class hides it
     * from {@code type} on the reduced classpath ({@code Symbol.hiddenIn}, which compares declared
     * types).
     */
    private boolean hiddenFrom(List<TypeElement> chain, ExecutableElement method) {
      TypeElement methodOwner = owner(method);
      for (TypeElement current : chain) {
        if (current == methodOwner) {
          return false;
        }
        List<ExecutableElement> entered =
            sourceTypes.contains(current)
                ? enteredByJavac(current, method)
                : overloadsOf(current, method);
        for (ExecutableElement hider : entered) {
          if (hider.getModifiers().contains(Modifier.STATIC)
              && (relate(null, method, hider, Relation.SUBSIGNATURE) != null
                  || types.isSubsignature(
                      executable(hider.asType()), executable(method.asType())))) {
            return true;
          }
        }
      }
      return false;
    }

    /**
     * Whether {@code method} overrides {@code overridden} as a member of {@code type} on the
     * reduced classpath, as {@code JavacElements.overrides} decides it: the method is not static
     * and, unless its class is a subtype of the bridged method's, is a member of {@code type}
     * ({@link #hiddenFrom}) while the bridged method is abstract or a default method; a generic
     * method never overrides a method without type parameters ({@link
     * #overridesOnReducedClasspath}).
     */
    private boolean overridesBridged(
        TypeElement type,
        List<TypeElement> chain,
        ExecutableElement method,
        ExecutableElement overridden,
        ExecutableType asMember) {
      if (method.getModifiers().contains(Modifier.STATIC)) {
        return false;
      }
      boolean direct =
          types.isSubtype(
              types.erasure(owner(method).asType()), types.erasure(owner(overridden).asType()));
      if (!direct) {
        Set<Modifier> overriddenModifiers = overridden.getModifiers();
        if ((!overriddenModifiers.contains(Modifier.ABSTRACT)
                && !overriddenModifiers.contains(Modifier.DEFAULT))
            || hiddenFrom(chain, method)) {
          return false;
        }
      }
      return overridesOnReducedClasspath(type, method, overridden, asMember);
    }

    /**
     * Whether {@code method}'s parameters, as members of {@code type}, are the bridged method's, as
     * {@code ElementsExtendedImpl.parameterTypesMatch} compares erasures: a missing class only
     * against the same missing class.
     */
    private boolean hasTheBridgedParameterTypes(
        TypeElement type, ExecutableElement method, ExecutableType asMember) {
      List<? extends TypeMirror> parameters = memberType(type, method).getParameterTypes();
      List<? extends TypeMirror> bridged = asMember.getParameterTypes();
      if (parameters.size() != bridged.size()) {
        return false;
      }
      for (int i = 0; i < parameters.size(); i++) {
        if (!Boolean.TRUE.equals(
            sameErasureOnReducedClasspath(parameters.get(i), bridged.get(i)))) {
          return false;
        }
      }
      return true;
    }

    /**
     * Whether the methods of the source class {@code owner} stand in for a dropped implementation
     * ({@code ElementsExtendedImpl.standsInForDroppedOverload}): no method javac enters there has
     * the bridged method's parameters as members of the checked class, and a declaration of the
     * class, entered or not, compares with them as the same or as unknown, an array facing a
     * missing class. Source-only ABI generation keeps that unknown only when the bridged method
     * belongs to an interface; this check keeps it for a class method too, the conservative answer
     * for finding lost bridges. Making the two match needs a census of the check's findings.
     */
    private boolean standsIn(
        TypeElement owner, ExecutableElement overridden, ExecutableType asMember) {
      if (!sourceTypes.contains(owner)) {
        return false;
      }
      for (ExecutableElement entered : enteredByJavac(owner, overridden)) {
        if (Boolean.TRUE.equals(looseParameters(entered, asMember))) {
          return false;
        }
      }
      for (ExecutableElement declared : overloadsOf(owner, overridden)) {
        if (!Boolean.FALSE.equals(looseParameters(declared, asMember))) {
          return true;
        }
      }
      return false;
    }

    /**
     * How {@code method}'s declared parameters compare with the bridged method's as members of the
     * checked class ({@code ElementsExtendedImpl.sameParameters} without {@code
     * arrayNeverMatchesMissingClass}): TRUE, FALSE, or null when an array faces a missing class.
     */
    @Nullable
    private Boolean looseParameters(ExecutableElement method, ExecutableType asMember) {
      List<? extends TypeMirror> parameters = executable(method.asType()).getParameterTypes();
      List<? extends TypeMirror> bridged = asMember.getParameterTypes();
      if (parameters.size() != bridged.size()) {
        return false;
      }
      Boolean result = true;
      for (int i = 0; i < parameters.size(); i++) {
        TypeMirror parameter = types.erasure(parameters.get(i));
        TypeMirror bridgedParameter = types.erasure(bridged.get(i));
        if (arrayDepth(parameter) != arrayDepth(bridgedParameter)) {
          if (missingComponent(parameter) || missingComponent(bridgedParameter)) {
            result = null;
            continue;
          }
          return false;
        }
        Boolean same = sameErasureOnReducedClasspath(parameter, bridgedParameter);
        if (same == null) {
          result = null;
        } else if (!same) {
          return false;
        }
      }
      return result;
    }

    /**
     * Whether two types have the same erasure on the reduced classpath ({@code
     * ElementsExtendedImpl.sameErasure}, both sides required missing): a missing class equals only
     * itself, and never a class that resolves.
     */
    @Nullable
    private Boolean sameErasureOnReducedClasspath(TypeMirror type, TypeMirror other) {
      TypeMirror erased = types.erasure(type);
      TypeMirror otherErased = types.erasure(other);
      if (arrayDepth(erased) != arrayDepth(otherErased)) {
        return false;
      }
      boolean missing = missingComponent(erased);
      boolean otherMissing = missingComponent(otherErased);
      if (missing || otherMissing) {
        Element element = types.asElement(component(erased));
        return missing
            && otherMissing
            && element != null
            && element.equals(types.asElement(component(otherErased)));
      }
      return types.isSameType(erased, otherErased);
    }

    private static int arrayDepth(TypeMirror type) {
      int depth = 0;
      while (type.getKind() == TypeKind.ARRAY) {
        depth++;
        type = ((ArrayType) type).getComponentType();
      }
      return depth;
    }

    private static TypeMirror component(TypeMirror type) {
      while (type.getKind() == TypeKind.ARRAY) {
        type = ((ArrayType) type).getComponentType();
      }
      return type;
    }

    private boolean missingComponent(TypeMirror type) {
      return isMissingClass(component(type));
    }

    /**
     * The missing classes in the parameter types, at any depth, of the bridged method as a member
     * of {@code type}, of the implementation, and of every method with their name and arity in
     * {@code type} and its superclasses.
     */
    private Set<TypeElement> involvedMissingClasses(
        TypeElement type,
        ExecutableElement implementation,
        ExecutableElement overridden,
        ExecutableType asMember) {
      Set<TypeElement> result = new HashSet<>();
      for (TypeMirror parameter : asMember.getParameterTypes()) {
        collectMissing(parameter, result, new HashSet<>());
      }
      for (TypeMirror parameter : executable(implementation.asType()).getParameterTypes()) {
        collectMissing(parameter, result, new HashSet<>());
      }
      for (TypeElement current = type; current != null; current = superclassOf(current)) {
        for (ExecutableElement method : overloadsOf(current, overridden)) {
          for (TypeMirror parameter : executable(method.asType()).getParameterTypes()) {
            collectMissing(parameter, result, new HashSet<>());
          }
        }
      }
      return result;
    }

    private void collectMissing(TypeMirror type, Set<TypeElement> result, Set<Element> variables) {
      switch (type.getKind()) {
        case ARRAY:
          collectMissing(((ArrayType) type).getComponentType(), result, variables);
          break;
        case WILDCARD:
          WildcardType wildcard = (WildcardType) type;
          if (wildcard.getExtendsBound() != null) {
            collectMissing(wildcard.getExtendsBound(), result, variables);
          }
          if (wildcard.getSuperBound() != null) {
            collectMissing(wildcard.getSuperBound(), result, variables);
          }
          break;
        case TYPEVAR:
          TypeVariable variable = (TypeVariable) type;
          if (variables.add(variable.asElement())) {
            collectMissing(variable.getUpperBound(), result, variables);
          }
          break;
        case INTERSECTION:
          for (TypeMirror bound : ((IntersectionType) type).getBounds()) {
            collectMissing(bound, result, variables);
          }
          break;
        case DECLARED:
          DeclaredType declared = (DeclaredType) type;
          TypeElement element = (TypeElement) declared.asElement();
          if (isMissing(element)) {
            result.add(element);
          }
          for (TypeMirror argument : declared.getTypeArguments()) {
            collectMissing(argument, result, variables);
          }
          TypeMirror enclosing = declared.getEnclosingType();
          if (enclosing.getKind() == TypeKind.DECLARED) {
            collectMissing(enclosing, result, variables);
          }
          break;
        // $CASES-OMITTED$
        default:
          break;
      }
    }

    /** Whether javac enters {@code method} in its own class on the reduced classpath. */
    private boolean enteredInOwner(ExecutableElement method) {
      return enteredByJavac(owner(method), method).contains(method);
    }

    /**
     * Whether {@link #enteredInOwner} holds once the providers of {@code assumed} are on the
     * reduced classpath.
     */
    private boolean enteredInOwnerWith(List<TypeElement> assumed, ExecutableElement method) {
      assumedProvided.addAll(assumed);
      try {
        return enteredInOwner(method);
      } finally {
        assumedProvided.removeAll(assumed);
      }
    }

    /**
     * The missing classes, at any depth, in the parameter and return types and the type-variable
     * bounds of the methods of {@code owner} with the name and arity of {@code method}: the ones
     * that decide which of them javac enters.
     */
    private Set<TypeElement> entryMissingClasses(TypeElement owner, ExecutableElement method) {
      Set<TypeElement> result = new HashSet<>();
      for (ExecutableElement other : overloadsOf(owner, method)) {
        ExecutableType type = executable(other.asType());
        for (TypeMirror parameter : type.getParameterTypes()) {
          collectMissing(parameter, result, new HashSet<>());
        }
        collectMissing(type.getReturnType(), result, new HashSet<>());
        for (TypeParameterElement variable : other.getTypeParameters()) {
          for (TypeMirror bound : variable.getBounds()) {
            collectMissing(bound, result, new HashSet<>());
          }
        }
      }
      return result;
    }

    /**
     * The methods of {@code owner} with the name and arity of {@code method} that javac enters on
     * the reduced classpath, in declaration order ({@code Check.checkUnique}). A method whose type
     * is erroneous ({@link #javacErroneous}) is entered without comparing it. Any other is compared
     * with the entered methods not flagged {@code CLASH}, the latest first, and the first that has
     * its arguments, strictly or by erasure ({@link #javacSameArguments}, {@link
     * #javacSameErasedArguments}), decides: when the two differ in varargs, or have the same
     * erasure only, it is entered, flagged {@code CLASH}; otherwise it is not entered.
     */
    private List<ExecutableElement> enteredByJavac(TypeElement owner, ExecutableElement method) {
      List<ExecutableElement> entered = new ArrayList<>();
      Set<ExecutableElement> clashing = new HashSet<>();
      for (ExecutableElement candidate : overloadsOf(owner, method)) {
        boolean enter = true;
        if (!javacErroneous(candidate)) {
          for (int i = entered.size() - 1; i >= 0; i--) {
            ExecutableElement earlier = entered.get(i);
            if (clashing.contains(earlier)
                || (!javacSameArguments(candidate, earlier, true)
                    && !javacSameErasedArguments(candidate, earlier))) {
              continue;
            }
            if (candidate.isVarArgs() != earlier.isVarArgs()
                || !javacSameArguments(candidate, earlier, false)) {
              clashing.add(candidate);
            } else {
              enter = false;
            }
            break;
          }
        }
        if (enter) {
          entered.add(candidate);
        }
      }
      return entered;
    }

    /**
     * Whether javac reads the type of {@code method}, declared in a source, as erroneous on the
     * reduced classpath ({@code MethodType.isErroneous}): a parameter type or the return type is
     * ({@link #javacErroneousType}).
     */
    private boolean javacErroneous(ExecutableElement method) {
      ExecutableType type = executable(method.asType());
      for (TypeMirror parameter : type.getParameterTypes()) {
        if (javacErroneousType(parameter)) {
          return true;
        }
      }
      return javacErroneousType(type.getReturnType());
    }

    /**
     * Whether javac reads {@code type}, written in a source, as erroneous on the reduced classpath
     * ({@code Type.isErroneous}): a missing class, an array of an erroneous type, or a class type
     * whose enclosing type or a type argument is erroneous. A wildcard or a type variable never is,
     * whatever its bounds name.
     */
    private boolean javacErroneousType(TypeMirror type) {
      switch (type.getKind()) {
        case ARRAY:
          return javacErroneousType(((ArrayType) type).getComponentType());
        case ERROR:
          return true;
        case DECLARED:
          DeclaredType declared = (DeclaredType) type;
          if (isMissing((TypeElement) declared.asElement())) {
            return true;
          }
          for (TypeMirror argument : declared.getTypeArguments()) {
            if (javacErroneousType(argument)) {
              return true;
            }
          }
          return javacErroneousType(declared.getEnclosingType());
        // $CASES-OMITTED$
        default:
          return false;
      }
    }

    /**
     * Whether two methods have the same arguments on the reduced classpath, as declared, as {@code
     * Types.hasSameArgs} decides it, a missing class a source names matching any type: both
     * generic, with as many type variables and the same bounds, reading {@code method}'s as {@code
     * other}'s, or neither, and the same parameter types. When {@code method} alone is generic, the
     * non-strict test compares its parameters as they are ({@code HasSameArgs.visitForAll}); a
     * method without type parameters never has a generic one's arguments ({@code
     * HasSameArgs.visitMethodType}).
     */
    private boolean javacSameArguments(
        ExecutableElement method, ExecutableElement other, boolean strict) {
      boolean methodGeneric = !method.getTypeParameters().isEmpty();
      boolean otherGeneric = !other.getTypeParameters().isEmpty();
      if ((otherGeneric && !methodGeneric) || (methodGeneric && !otherGeneric && strict)) {
        return false;
      }
      boolean methodInSource = sourceTypes.contains(owner(method));
      boolean otherInSource = sourceTypes.contains(owner(other));
      Match match = new Match();
      Map<Element, Element> renaming =
          methodGeneric && otherGeneric
              ? sameBoundsRenaming(method, methodInSource, other, otherInSource, match)
              : Collections.emptyMap();
      return renaming != null
          && sameParameters(
              executable(method.asType()).getParameterTypes(),
              methodInSource,
              executable(other.asType()).getParameterTypes(),
              otherInSource,
              renaming,
              match);
    }

    /**
     * Whether the erasures of two methods' types have the same arguments on the reduced classpath
     * ({@code Types.hasSameArgs} of {@code Types.erasure}), a missing class a source names matching
     * any type.
     */
    private boolean javacSameErasedArguments(ExecutableElement method, ExecutableElement other) {
      return sameParameters(
          erasures(executable(method.asType()).getParameterTypes()),
          sourceTypes.contains(owner(method)),
          erasures(executable(other.asType()).getParameterTypes()),
          sourceTypes.contains(owner(other)),
          Collections.emptyMap(),
          new Match());
    }

    private List<TypeMirror> erasures(List<? extends TypeMirror> parameters) {
      List<TypeMirror> result = new ArrayList<>();
      for (TypeMirror parameter : parameters) {
        result.add(types.erasure(parameter));
      }
      return result;
    }

    /**
     * Whether {@code method} overrides {@code overridden}, as a member of {@code type}, on the
     * reduced classpath ({@code Types.isSubSignature}): its parameters are the same as the bridged
     * method's, both generic with as many type variables and the same bounds, reading the bridged
     * method's type variables as the method's, or neither generic; or, for a method without type
     * parameters, the same as the erasures of the bridged method's. A generic method never
     * overrides a method without type parameters. Whether a source names a missing class at a
     * position of the bridged method is decided by {@link #positionNamedBySource}.
     */
    private boolean overridesOnReducedClasspath(
        TypeElement type,
        ExecutableElement method,
        ExecutableElement overridden,
        ExecutableType asMember) {
      ExecutableType methodType = memberType(type, method);
      List<? extends TypeMirror> bridged = asMember.getParameterTypes();
      List<? extends TypeMirror> declared = executable(overridden.asType()).getParameterTypes();
      List<? extends TypeMirror> parameters = methodType.getParameterTypes();
      if (bridged.size() != parameters.size() || declared.size() != parameters.size()) {
        return false;
      }
      boolean methodInSource = sourceTypes.contains(owner(method));
      boolean overriddenInSource = sourceTypes.contains(owner(overridden));
      boolean methodGeneric = !method.getTypeParameters().isEmpty();
      boolean overriddenGeneric = !overridden.getTypeParameters().isEmpty();
      if (methodGeneric && !overriddenGeneric) {
        return false;
      }
      Map<Element, Element> renaming = Collections.emptyMap();
      if (methodGeneric) {
        renaming = typeVariableRenaming(asMember, overriddenInSource, methodType, methodInSource);
        if (renaming == null) {
          return false;
        }
      }
      boolean[] passes =
          methodGeneric
              ? new boolean[] {false}
              : overriddenGeneric ? new boolean[] {true} : new boolean[] {false, true};
      for (boolean erased : passes) {
        boolean same = true;
        for (int i = 0; i < parameters.size() && same; i++) {
          TypeMirror bridgedParameter = erased ? types.erasure(bridged.get(i)) : bridged.get(i);
          same =
              sameOnReducedClasspath(
                  bridgedParameter,
                  positionNamedBySource(overridden, i),
                  parameters.get(i),
                  methodInSource,
                  renaming,
                  new Match());
        }
        if (same) {
          return true;
        }
      }
      return false;
    }

    /**
     * Whether a source of this compilation names the type at parameter {@code index} of {@code
     * overridden} as a member of the checked class, so that a missing class there is javac's error
     * type: the bridged method is declared in a source, or the parameter is a type variable of the
     * bridged method's class, which takes the type argument the checked class's sources write (a
     * type argument only a class file writes is not modelled). A type variable of the method itself
     * erases to its bound, named where the method is declared.
     */
    private boolean positionNamedBySource(ExecutableElement overridden, int index) {
      if (sourceTypes.contains(owner(overridden))) {
        return true;
      }
      List<? extends TypeMirror> declared = executable(overridden.asType()).getParameterTypes();
      if (index >= declared.size()) {
        return false;
      }
      TypeMirror declaredParameter = component(declared.get(index));
      return declaredParameter.getKind() == TypeKind.TYPEVAR
          && ((TypeParameterElement) ((TypeVariable) declaredParameter).asElement())
                  .getGenericElement()
              instanceof TypeElement;
    }

    /**
     * The renaming of {@code type}'s type variables to {@code other}'s when they are as many and
     * have the same upper bounds ({@code Types.hasSameBounds}, {@link #sameUpperBounds}), or null.
     */
    @Nullable
    private Map<Element, Element> typeVariableRenaming(
        ExecutableType type, boolean typeInSource, ExecutableType other, boolean otherInSource) {
      List<? extends TypeVariable> variables = type.getTypeVariables();
      List<? extends TypeVariable> otherVariables = other.getTypeVariables();
      if (variables.size() != otherVariables.size()) {
        return null;
      }
      Map<Element, Element> renaming = new HashMap<>();
      for (int i = 0; i < variables.size(); i++) {
        renaming.put(variables.get(i).asElement(), otherVariables.get(i).asElement());
      }
      for (int i = 0; i < variables.size(); i++) {
        if (!sameUpperBounds(
            upperBounds(variables.get(i)),
            typeInSource,
            upperBounds(otherVariables.get(i)),
            otherInSource,
            renaming,
            new Match())) {
          return null;
        }
      }
      return renaming;
    }

    /**
     * Whether two type variables have the same upper bounds on the reduced classpath, as {@code
     * Types.isSameTypeVisitor} compares them: two single bounds as types ({@link
     * #sameOnReducedClasspath}); a single bound that is a missing class a source names, an error
     * type, against any bound; two intersections by their class parts, then their interfaces paired
     * by class ({@code visitClassType}'s map keyed by the interfaces' symbols). The first bound of
     * an intersection is its class part when it is a class, or a missing class a source names;
     * otherwise the class part is {@code Object} and every bound is an interface.
     */
    private boolean sameUpperBounds(
        List<? extends TypeMirror> bounds,
        boolean inSource,
        List<? extends TypeMirror> otherBounds,
        boolean otherInSource,
        Map<Element, Element> renaming,
        Match match) {
      if (bounds.size() == 1 && otherBounds.size() == 1) {
        return sameOnReducedClasspath(
            bounds.get(0), inSource, otherBounds.get(0), otherInSource, renaming, match);
      }
      if (bounds.size() == 1 || otherBounds.size() == 1) {
        TypeElement missing =
            bounds.size() == 1
                ? missingClass(bounds.get(0), inSource)
                : missingClass(otherBounds.get(0), otherInSource);
        if (missing == null) {
          return false;
        }
        match.missing.add(missing);
        match.alone.add(missing);
        return true;
      }
      boolean classPart = isClassPart(bounds.get(0), inSource);
      boolean otherClassPart = isClassPart(otherBounds.get(0), otherInSource);
      if (classPart != otherClassPart
          && !(classPart && missingClass(bounds.get(0), inSource) != null)
          && !(otherClassPart && missingClass(otherBounds.get(0), otherInSource) != null)) {
        return false;
      }
      if (classPart
          && otherClassPart
          && !sameOnReducedClasspath(
              bounds.get(0), inSource, otherBounds.get(0), otherInSource, renaming, match)) {
        return false;
      }
      List<? extends TypeMirror> interfaces = classPart ? bounds.subList(1, bounds.size()) : bounds;
      List<? extends TypeMirror> otherInterfaces =
          otherClassPart ? otherBounds.subList(1, otherBounds.size()) : otherBounds;
      if (interfaces.size() != otherInterfaces.size()) {
        return false;
      }
      for (TypeMirror otherInterface : otherInterfaces) {
        TypeMirror paired = null;
        for (TypeMirror candidate : interfaces) {
          Element element = types.asElement(candidate);
          if (element != null && element.equals(types.asElement(otherInterface))) {
            paired = candidate;
            break;
          }
        }
        if (paired == null
            || !sameOnReducedClasspath(
                paired, inSource, otherInterface, otherInSource, renaming, match)) {
          return false;
        }
      }
      return true;
    }

    /**
     * Whether the first bound of an intersection is its class part: a class, or a missing class a
     * source names, which javac reads as an error type and makes the class part.
     */
    private boolean isClassPart(TypeMirror bound, boolean inSource) {
      if (missingClass(bound, inSource) != null) {
        return true;
      }
      Element element = types.asElement(bound);
      return element != null && element.getKind() != ElementKind.INTERFACE;
    }

    private static List<? extends TypeMirror> upperBounds(TypeVariable variable) {
      TypeMirror bound = variable.getUpperBound();
      return bound.getKind() == TypeKind.INTERSECTION
          ? ((IntersectionType) bound).getBounds()
          : Collections.singletonList(bound);
    }

    /** 3 for public, 2 for protected, 1 for package access and 0 for private. */
    private static int accessLevel(ExecutableElement method) {
      Set<Modifier> modifiers = method.getModifiers();
      if (modifiers.contains(Modifier.PUBLIC)) {
        return 3;
      }
      if (modifiers.contains(Modifier.PROTECTED)) {
        return 2;
      }
      return modifiers.contains(Modifier.PRIVATE) ? 0 : 1;
    }

    /**
     * The superclass whose ABI lost {@code bridgeMethod}, or null when the bridge is the class's
     * own. javac adds a bridge whose implementation a superclass declares only when the VM would
     * not reach it otherwise; when that superclass is itself a subtype of the bridged method's
     * type, javac gives the superclass the bridge too, so its class ABI carries it and an edge in
     * its target restores it. kotlinc does not write such bridges, so a Kotlin superclass never
     * carries one and the bridge stays the subclass's own; nor does a superclass that declares a
     * method with the bridge's descriptor ({@link #declaresErasedDescriptor}).
     */
    @Nullable
    private TypeElement lostInSuperclass(TypeElement type, BridgeMethod bridgeMethod) {
      if (bridgeMethod.from == bridgeMethod.to) {
        return null;
      }
      TypeElement implementationOwner = owner(bridgeMethod.from);
      if (implementationOwner == type
          || sourceTypes.contains(implementationOwner)
          || isKotlinCompiled(implementationOwner)
          || declaresErasedDescriptor(implementationOwner, bridgeMethod.to)) {
        return null;
      }
      TypeElement bridgedOwner = owner(bridgeMethod.to);
      return types.isSubtype(
              types.erasure(implementationOwner.asType()), types.erasure(bridgedOwner.asType()))
          ? implementationOwner
          : null;
    }

    private static boolean isKotlinCompiled(TypeElement type) {
      for (AnnotationMirror annotation : type.getAnnotationMirrors()) {
        Element annotationType = annotation.getAnnotationType().asElement();
        if (annotationType instanceof TypeElement
            && ((TypeElement) annotationType).getQualifiedName().contentEquals("kotlin.Metadata")) {
          return true;
        }
      }
      return false;
    }

    private static TypeElement owner(Element member) {
      Element enclosing = member.getEnclosingElement();
      if (!(enclosing instanceof TypeElement)) {
        throw new IllegalStateException("Not a type member: " + member);
      }
      return (TypeElement) enclosing;
    }

    private static ExecutableType executable(TypeMirror type) {
      if (!(type instanceof ExecutableType)) {
        throw new IllegalStateException("Not an executable type: " + type);
      }
      return (ExecutableType) type;
    }

    /**
     * Whether source-only ABI generation lacks {@code type}. A class that an annotation processor
     * which does not affect the ABI generates in this compilation counts as missing: source-only
     * ABI generation does not run that processor.
     */
    private boolean isMissing(TypeElement type) {
      if (assumedProvided.contains(type)) {
        return false;
      }
      return !isInSystemModule(type)
          && ((!sourceTypes.contains(type) && !fileManager.typeWillBeAvailable(type))
              || isFromNonAbiProcessor(type));
    }

    private boolean isFromNonAbiProcessor(TypeElement type) {
      Element topLevel = type;
      while (topLevel.getEnclosingElement() instanceof TypeElement) {
        topLevel = topLevel.getEnclosingElement();
      }
      return topLevel instanceof TypeElement
          && typesFromNonAbiProcessors.contains(
              ((TypeElement) topLevel).getQualifiedName().toString());
    }

    /**
     * Whether the members javac holds for {@code type} include a bridge method. Once javac has
     * generated {@code type}, they include every bridge method javac gives it. True when the
     * members are not known.
     */
    private static boolean hasBridgeMembers(TypeElement type) {
      if (!(type instanceof Symbol.ClassSymbol)) {
        return true;
      }
      Iterable<Symbol> members = javacMembers((Symbol.ClassSymbol) type);
      if (members == null) {
        return true;
      }
      for (Symbol member : members) {
        if (member instanceof Symbol.MethodSymbol && (member.flags() & Flags.BRIDGE) != 0) {
          return true;
        }
      }
      return false;
    }

    /** The members javac holds for {@code type}, or null when they are not known. */
    @Nullable
    private static Iterable<Symbol> javacMembers(Symbol.ClassSymbol type) {
      com.sun.tools.javac.code.Scope.WriteableScope members;
      try {
        members = type.members();
      } catch (Symbol.CompletionFailure e) {
        return null;
      }
      return members == null ? null : members.getSymbols();
    }

    private void collectMissingSupertypes(
        TypeElement type, Set<TypeElement> visited, Set<String> missingTypes) {
      for (TypeMirror supertype : directSupertypes(type)) {
        if (supertype.getKind() != TypeKind.DECLARED) {
          continue;
        }
        TypeElement supertypeElement = (TypeElement) ((DeclaredType) supertype).asElement();
        if (!visited.add(supertypeElement)) {
          continue;
        }
        if (isMissing(supertypeElement)) {
          missingTypes.add(supertypeElement.getQualifiedName().toString());
        }
        collectMissingSupertypes(supertypeElement, visited, missingTypes);
      }
    }

    private static Set<TypeElement> signatureClasses(ExecutableType method) {
      Set<TypeElement> result = new HashSet<>();
      List<TypeMirror> signature = new ArrayList<>(method.getParameterTypes());
      signature.add(method.getReturnType());
      for (TypeMirror type : signature) {
        TypeElement erased = erasedClass(type);
        if (erased != null) {
          result.add(erased);
        }
      }
      return result;
    }

    /**
     * The classes the thrown types of a method erase to. A bridge carries the erased thrown types
     * of the method it bridges, so a missing one gets the wrong `Exceptions` attribute or loses the
     * bridge, as a missing parameter or return class does.
     */
    private static Set<TypeElement> thrownClasses(ExecutableType method) {
      Set<TypeElement> result = new HashSet<>();
      for (TypeMirror thrown : method.getThrownTypes()) {
        TypeElement erased = erasedClass(thrown);
        if (erased != null) {
          result.add(erased);
        }
      }
      return result;
    }

    /**
     * Whether the type comes from a named module. Buck compiles against the system modules and the
     * classpath only, so a named module is a system module, which source-only ABI generation always
     * has. Without the module system (source level 8), JDK types come from the platform classpath,
     * which the availability check already covers.
     */
    private boolean isInSystemModule(TypeElement type) {
      ModuleElement module = elements.getModuleOf(type);
      return module != null && !module.isUnnamed();
    }

    private String describeBridge(ExecutableElement overridden) {
      return overridden.getSimpleName() + types.erasure(overridden.asType()).toString();
    }

    private void ensureAbsentOrComplete(TypeMirror typeMirror, TreePath path) {
      if (typeMirror.getKind() != TypeKind.DECLARED) {
        return;
      }

      DeclaredType declaredType = (DeclaredType) typeMirror;
      TypeElement typeElement = (TypeElement) declaredType.asElement();
      CompletedType completedType = Objects.requireNonNull(completer.complete(typeElement, true));

      switch (completedType.kind) {
        case COMPLETED_TYPE:
        case PARTIALLY_COMPLETED_TYPE:
        case ERROR_TYPE:
          // These are all fine
          break;
        case CRASH:
          reportMissingDeps(completedType, path);
          break;
      }
    }

    public void reportMissingDeps(CompletedType type, TreePath path) {
      // TODO: Different message based on kind.
      trees.printMessage(
          messageKind,
          String.format(
              "Source-only ABI generation requires that this type be unavailable, or that all of"
                  + " its superclasses/interfaces be available.\n"
                  + "To fix, add the following rules to source_only_abi_deps in %s: %s",
              ruleInfo.getRuleName(),
              type.getMissingDependencies().stream().sorted().collect(Collectors.joining(", "))),
          path.getLeaf(),
          path.getCompilationUnit());
    }

    public void reportMissingDeps(ResolvedType type, TreePath path) {
      trees.printMessage(
          messageKind,
          String.format(
              "Source-only ABI generation requires that this type be unavailable, or that all of"
                  + " its superclasses/interfaces be available.\n"
                  + "To fix, add the following rules to source_only_abi_deps in %s: %s",
              ruleInfo.getRuleName(),
              type.missingDependencies.stream().sorted().collect(Collectors.joining(", "))),
          path.getLeaf(),
          path.getCompilationUnit());
    }

    @Override
    public void onImport(
        boolean isStatic,
        boolean isStarImport,
        TreePath leafmostElementPath,
        QualifiedNameable leafmostElement,
        @Nullable Name memberName) {
      if (!reducedClasspathChecksOnly && leafmostElement.getKind() != ElementKind.PACKAGE) {
        if (isStatic) {
          CompletedType completedType = completer.complete(leafmostElement, true);
          if (completedType != null
              && (completedType.kind == CompletedTypeKind.CRASH
                  || completedType.kind == CompletedTypeKind.PARTIALLY_COMPLETED_TYPE)) {
            reportMissingDeps(completedType, leafmostElementPath);
          }
        } else {
          ResolvedType compilerResolvedType = compilerResolver.resolve(leafmostElementPath);
          if (compilerResolvedType != null) {
            switch (compilerResolvedType.kind) {
              case CRASH:
                reportMissingDeps(compilerResolvedType, leafmostElementPath);
                break;
              case RESOLVED_TYPE:
                // Nothing to do; it would resolve fine
                break;
              // $CASES-OMITTED$
              default:
                {
                  TreeBackedResolvedType treeBackedResolvedType =
                      treeBackedResolver.resolve(leafmostElementPath);
                  if (!treeBackedResolvedType.isCorrect()) {
                    if (treeBackedResolvedType.isCorrectable()) {
                      treeBackedResolvedType.reportErrors(messageKind);
                    } else {
                      reportMissingDeps(compilerResolvedType, leafmostElementPath);
                    }
                  }
                }
                break;
            }
          }
        }
      }

      if (!isStatic) {
        if (!isStarImport) {
          imports.importType((TypeElement) leafmostElement, leafmostElementPath);
        } else {
          imports.importMembers(leafmostElement, leafmostElementPath);
        }
      } else if (!isStarImport) {
        imports.importStatic((TypeElement) leafmostElement, Objects.requireNonNull(memberName));
      } else {
        imports.importStaticMembers((TypeElement) leafmostElement);
        staticStarImports.putIfAbsent((TypeElement) leafmostElement, leafmostElementPath);
      }
    }

    private boolean isInDiscardedSourceAnnotation(TreePath path) {
      for (TreePath current = path;
          current.getParentPath() != null;
          current = current.getParentPath()) {
        if (!(current.getLeaf() instanceof AnnotationTree)) {
          continue;
        }
        AnnotationTree annotation = (AnnotationTree) current.getLeaf();
        // Annotation values and defaults are emitted regardless of their own retention.
        switch (current.getParentPath().getLeaf().getKind()) {
          case MODIFIERS:
          case ANNOTATED_TYPE:
          case TYPE_PARAMETER:
          case COMPILATION_UNIT:
          case PACKAGE:
            Element element =
                trees.getElement(new TreePath(current, annotation.getAnnotationType()));
            if (element == null || element.getKind() != ElementKind.ANNOTATION_TYPE) {
              return false;
            }
            Retention retention = element.getAnnotation(Retention.class);
            return retention != null && retention.value() == RetentionPolicy.SOURCE;
          default:
            break;
        }
      }
      return false;
    }

    @Override
    public void onTypeReferenceFound(
        TypeElement canonicalTypeElement, TreePath path, Element referencingElement) {
      if (reducedClasspathChecksOnly) {
        Tree.Kind kind = path.getLeaf().getKind();
        if ((kind != Tree.Kind.IDENTIFIER && kind != Tree.Kind.MEMBER_SELECT)
            || isInDiscardedSourceAnnotation(path)
            || isOutsideAbi(referencingElement)
            || !isReachableFromOutside(referencingElement)) {
          return;
        }
      }
      compilerResolver.setImports(imports);
      treeBackedResolver.setImports(imports);
      ResolvedType compilerResolvedType = compilerResolver.resolve(path);

      if (reducedClasspathChecksOnly) {
        if (!compilerResolvedType.missingMemberSupertypes.isEmpty()) {
          trees.printMessage(
              messageKind,
              inheritedMemberTypeMessage(
                  canonicalTypeElement, path, compilerResolvedType.missingMemberSupertypes),
              path.getLeaf(),
              path.getCompilationUnit());
        } else {
          recordStarImportSupplying(path);
        }
        return;
      }

      if (compilerResolvedType.kind != ResolvedTypeKind.RESOLVED_TYPE) {
        TreeBackedResolvedType treeBackedResolvedType = treeBackedResolver.resolve(path);
        if (!treeBackedResolvedType.isCorrect()) {
          if (treeBackedResolvedType.isCorrectable()) {
            treeBackedResolvedType.reportErrors(messageKind);
          } else {
            reportMissingDeps(compilerResolvedType, path);
          }
        }
      }
    }

    /**
     * Records the on-demand import that alone supplies the type named by the simple name at {@code
     * path}, when source-only ABI generation cannot find the type's class on the reduced classpath.
     * There, nothing binds the name to the import's type, so the ABI names a class of this file's
     * package instead. A single-type import, a top-level class of the file's package or a class the
     * file declares binds the name first; javac resolves the name to that class, which no on-demand
     * import supplies, and {@link #recordOnDemandImportShadowing} checks a class of the package.
     */
    private void recordStarImportSupplying(TreePath path) {
      // A qualified name `Bar.Nested` resolves through its leftmost identifier. The compile's
      // attributed symbol for that identifier tells a type (checked like a simple name) from a
      // package (a fully qualified name, which needs no import).
      TreePath head = path;
      while (head.getLeaf().getKind() == Tree.Kind.MEMBER_SELECT) {
        head = new TreePath(head, ((MemberSelectTree) head.getLeaf()).getExpression());
      }
      if (head.getLeaf().getKind() != Tree.Kind.IDENTIFIER) {
        return;
      }
      Element element = trees.getElement(head);
      if (!(element instanceof TypeElement)) {
        return;
      }
      TypeElement type = (TypeElement) element;
      if (imports.isSingleTypeImported(type)) {
        return;
      }
      if (type.getEnclosingElement() == enclosingPackage) {
        recordOnDemandImportShadowing(head, type);
        return;
      }
      TreePath importPath = imports.getOnDemandImportLocation(type);
      if (importPath == null) {
        TypeElement container = imports.getOnDemandStaticImportContainer(type);
        if (container == null || container != type.getEnclosingElement()) {
          return;
        }
        importPath = staticStarImports.get(container);
        if (importPath == null) {
          return;
        }
      }
      if (isAvailableToSourceOnlyAbi(type)) {
        return;
      }
      TreePath location = importPath;
      StarImport starImport =
          starImports.computeIfAbsent(location.getLeaf(), leaf -> new StarImport(location));
      starImport.types.add(type.getQualifiedName().toString());
      if (isGeneratedByNonAbiProcessor(type)) {
        starImport.typesFromNonAbiProcessors.add(type.getQualifiedName().toString());
      }
    }

    /**
     * Whether source-only ABI generation finds {@code type}: the reduced classpath or this
     * compilation provides it, and no annotation processor that does not affect the ABI generates
     * it. Source-only ABI generation does not run those processors.
     */
    private boolean isAvailableToSourceOnlyAbi(TypeElement type) {
      return fileManager.typeWillBeAvailable(type) && !isGeneratedByNonAbiProcessor(type);
    }

    /**
     * Whether an annotation processor that does not affect the ABI generates {@code type}, or the
     * class it is nested in, in this compilation.
     */
    private boolean isGeneratedByNonAbiProcessor(TypeElement type) {
      TypeElement topLevel = type;
      while (topLevel.getEnclosingElement() instanceof TypeElement) {
        topLevel = (TypeElement) topLevel.getEnclosingElement();
      }
      return typesFromNonAbiProcessors.contains(topLevel.getQualifiedName().toString());
    }

    /**
     * Records the on-demand import whose class source-only ABI generation takes for the simple name
     * at {@code head} instead of {@code type}, a top-level class of the file's own package. The
     * package shadows every on-demand import, so javac resolves the name to {@code type}; when the
     * reduced classpath lacks {@code type} but has a class of that name that an on-demand import
     * supplies (a package or type import, a static import, or the implicit import of {@code
     * java.lang}), source-only ABI generation resolves the name to that class, and the ABI names
     * the wrong class without an error. Source-only ABI generation also lacks {@code type} when
     * only an annotation processor that does not affect the ABI generates it. The implicit import
     * has no line of its own, so its record sits at the first such name in the file.
     */
    private void recordOnDemandImportShadowing(TreePath head, TypeElement type) {
      if (isAvailableToSourceOnlyAbi(type)) {
        return;
      }
      Name name = type.getSimpleName();
      TreePath location = null;
      TypeElement competitor = null;
      boolean implicit = false;
      for (TypeElement candidate : imports.getOnDemandTypes(name)) {
        if (candidate.equals(type) || !isAvailableToSourceOnlyAbi(candidate)) {
          continue;
        }
        TreePath importPath = imports.getOnDemandImportLocation(candidate);
        if (importPath == null) {
          if (location == null && competitor == null) {
            competitor = candidate;
            implicit = true;
          }
        } else if (location == null || isBefore(importPath, location)) {
          location = importPath;
          competitor = candidate;
          implicit = false;
        }
      }
      for (TypeElement container : imports.getOnDemandStaticTypeImportContainers(name)) {
        TreePath importPath = staticStarImports.get(container);
        if (importPath == null || (location != null && !isBefore(importPath, location))) {
          continue;
        }
        for (TypeElement member :
            Objects.requireNonNull(ElementFilter.typesIn(elements.getAllMembers(container)))) {
          if (member.getSimpleName().contentEquals(name)
              && member.getModifiers().contains(Modifier.STATIC)
              && imports.exposesMember(container, member)
              && isAvailableToSourceOnlyAbi(member)) {
            location = importPath;
            competitor = member;
            implicit = false;
            break;
          }
        }
      }
      if (competitor == null) {
        return;
      }
      TreePath recordPath = implicit ? head : Objects.requireNonNull(location);
      Shadowing shadowing =
          implicit
              ? implicitShadowings.computeIfAbsent(type, ignored -> new Shadowing(recordPath, true))
              : shadowings.computeIfAbsent(
                  recordPath.getLeaf(), ignored -> new Shadowing(recordPath, false));
      shadowing.competitors.put(
          type.getQualifiedName().toString(), competitor.getQualifiedName().toString());
      if (isGeneratedByNonAbiProcessor(type)) {
        shadowing.typesFromNonAbiProcessors.add(type.getQualifiedName().toString());
      }
    }

    private boolean isBefore(TreePath first, TreePath second) {
      return trees.getSourcePositions().getStartPosition(compilationUnit, first.getLeaf())
          < trees.getSourcePositions().getStartPosition(compilationUnit, second.getLeaf());
    }

    /**
     * Reports each on-demand import that {@link #recordStarImportSupplying} and {@link
     * #recordOnDemandImportShadowing} recorded.
     */
    void reportStarImports() {
      for (StarImport starImport : starImports.values()) {
        trees.printMessage(
            messageKind, starImportMessage(starImport), starImport.path.getLeaf(), compilationUnit);
      }
      for (Shadowing shadowing : shadowings.values()) {
        trees.printMessage(
            messageKind, shadowingMessage(shadowing), shadowing.path.getLeaf(), compilationUnit);
      }
      for (Shadowing shadowing : implicitShadowings.values()) {
        trees.printMessage(
            messageKind, shadowingMessage(shadowing), shadowing.path.getLeaf(), compilationUnit);
      }
    }

    /**
     * The error for classes of the file's own package that source-only ABI generation replaces with
     * classes an on-demand import supplies, because it lacks them. Tooling parses the last line,
     * which names the classes of the package: their providers are the edges.
     */
    private String shadowingMessage(Shadowing shadowing) {
      String simpleNames =
          shadowing.competitors.keySet().stream()
              .map(qualifiedName -> qualifiedName.substring(qualifiedName.lastIndexOf('.') + 1))
              .collect(Collectors.joining(", "));
      String packageTypes = String.join(", ", shadowing.competitors.keySet());
      String importedTypes = String.join(", ", shadowing.competitors.values());
      boolean plural = shadowing.competitors.size() > 1;
      Set<String> packageTypeSet = shadowing.competitors.keySet();
      String resolution =
          String.format(
              "Source-only ABI generation resolves %s %sto %s, but the compile resolves %s to %s"
                  + " of the file's own package, which %s.\n",
              simpleNames,
              shadowing.implicit ? "" : "through this on-demand import ",
              importedTypes,
              plural ? "them" : "it",
              packageTypes,
              unavailableReason(packageTypeSet, shadowing.typesFromNonAbiProcessors));
      String edge = providerEdge(packageTypeSet, shadowing.typesFromNonAbiProcessors);
      String fix;
      if (shadowing.implicit) {
        fix = String.format("Write %s as %s%s.\n", simpleNames, packageTypes, edge);
      } else {
        fix =
            String.format(
                "Import the names the file uses from this import explicitly (arc aast codemod"
                    + " --jast kosabiexpandjavastarimports %s -- --only-locations %s)%s.\n",
                ruleInfo.getRuleName(), codemodLocation(shadowing.path.getLeaf()), edge);
      }
      return resolution + fix + "KOSABI_JASABI_STAR_IMPORT: " + packageTypes;
    }

    /**
     * An on-demand import, or the implicit import of {@code java.lang}, and the classes of the
     * file's package that source-only ABI generation replaces with its classes.
     */
    private static final class Shadowing {
      private final TreePath path;
      private final boolean implicit;
      private final Map<String, String> competitors = new TreeMap<>();
      private final Set<String> typesFromNonAbiProcessors = new TreeSet<>();

      private Shadowing(TreePath path, boolean implicit) {
        this.path = path;
        this.implicit = implicit;
      }
    }

    /**
     * The error for an on-demand import that alone supplies types the file's ABI names, when
     * source-only ABI generation lacks their classes. Tooling parses the last line.
     */
    private String starImportMessage(StarImport starImport) {
      String simpleNames =
          starImport.types.stream()
              .map(name -> name.substring(name.lastIndexOf('.') + 1))
              .collect(Collectors.joining(", "));
      String qualifiedNames = String.join(", ", starImport.types);
      String packageName = enclosingPackage.getQualifiedName().toString();
      return String.format(
          "Source-only ABI generation resolves %s into package %s: this on-demand import alone"
              + " supplies the file's API with %s, and %s %s.\n"
              + "Import %s explicitly (arc aast codemod --jast kosabiexpandjavastarimports %s --"
              + " --only-locations %s)%s.\n"
              + "KOSABI_JASABI_STAR_IMPORT: %s",
          simpleNames,
          packageName.isEmpty() ? "(default)" : packageName,
          simpleNames,
          unavailableReason(starImport.types, starImport.typesFromNonAbiProcessors),
          qualifiedNames,
          simpleNames,
          ruleInfo.getRuleName(),
          codemodLocation(starImport.path.getLeaf()),
          providerEdge(starImport.types, starImport.typesFromNonAbiProcessors),
          qualifiedNames);
    }

    /**
     * Why source-only ABI generation lacks {@code types}, as the subject and verb of a clause
     * naming them.
     */
    private static String unavailableReason(Set<String> types, Set<String> generated) {
      if (generated.isEmpty()) {
        return "the reduced classpath lacks";
      }
      if (generated.equals(types)) {
        return "only an annotation processor that does not affect the ABI generates";
      }
      return "the reduced classpath lacks or only an annotation processor that does not affect the"
          + " ABI generates";
    }

    /**
     * The alternative fix for those of {@code types} that another target provides: a class an
     * annotation processor generates in this compilation has no provider to add.
     */
    private String providerEdge(Set<String> types, Set<String> generated) {
      String provided =
          types.stream()
              .filter(name -> !generated.contains(name))
              .collect(Collectors.joining(", "));
      if (provided.isEmpty()) {
        return "";
      }
      return String.format(
          ", or add the provider of %s to source_only_abi_deps in %s",
          provided, ruleInfo.getRuleName());
    }

    /**
     * The location the codemod's {@code --only-locations} takes for {@code tree}. javac keeps no
     * line map when line debug information is off ({@code -g:none}), so the line is then left for
     * the reader to fill in from the diagnostic.
     */
    private String codemodLocation(Tree tree) {
      LineMap lineMap = compilationUnit.getLineMap();
      if (lineMap == null) {
        return "<path of this file>:<line of this import>";
      }
      return "<path of this file>:"
          + lineMap.getLineNumber(
              trees.getSourcePositions().getStartPosition(compilationUnit, tree));
    }

    /** An on-demand import, and the types it alone supplies to the file's ABI. */
    private static final class StarImport {
      private final TreePath path;
      private final Set<String> types = new TreeSet<>();
      private final Set<String> typesFromNonAbiProcessors = new TreeSet<>();

      private StarImport(TreePath path) {
        this.path = path;
      }
    }

    /**
     * The error for a reference that names an inherited member type through supertypes missing from
     * the source-only ABI classpath. It lists the spellings that name the type without those
     * supertypes: through its declaring type, fully qualified, or imported. Only when none of them
     * can name it here does it ask for the providers of the missing supertypes. Tooling parses the
     * first sentence and the last line.
     */
    private String inheritedMemberTypeMessage(
        TypeElement memberType, TreePath path, Set<String> missingSupertypes) {
      String canonicalName = memberType.getQualifiedName().toString();
      StringBuilder message =
          new StringBuilder(
              String.format(
                  "Inherited member type %s requires missing supertypes during source-only ABI"
                      + " generation.\n",
                  canonicalName));
      List<TypeElement> chain = enclosingChain(memberType);
      String unnameable = whyNoSpellingNames(chain, path);
      if (unnameable == null) {
        String declaringSpelling =
            chain.stream()
                .map(type -> type.getSimpleName().toString())
                .collect(Collectors.joining("."));
        TypeElement top = chain.get(0);
        CompilationUnitTree unit = path.getCompilationUnit();
        List<String> spellings = new ArrayList<>();
        if (!simpleNameIsTaken(top, unit) && !isShadowed(top, path)) {
          spellings.add(
              simpleNameIsVisible(top, unit)
                  ? declaringSpelling
                  : String.format(
                      "%s (with import %s;)", declaringSpelling, top.getQualifiedName()));
        }
        spellings.add(canonicalName);
        message.append("Refer to it without those supertypes: write ");
        message.append(String.join(" or ", spellings));
        if (isImportable(chain, unit) && !isShadowed(memberType, path)) {
          message.append(
              String.format(
                  ", or add import %s; and write %s", canonicalName, memberType.getSimpleName()));
        }
        message.append(".\n");
        message.append(
            String.format(
                "To write %s automatically, run: arc aast codemod --jast"
                    + " qualifyinheritedmembertypes %s -- -member-types %s\n",
                spellings.get(0).equals(canonicalName) ? canonicalName : declaringSpelling,
                ruleInfo.getRuleName(),
                canonicalName));
      } else {
        message.append(
            String.format(
                "No spelling names it here without those supertypes: %s. Add the providers of the"
                    + " following classes to source_only_abi_deps in %s.\n",
                unnameable, ruleInfo.getRuleName()));
      }
      message.append("KOSABI_JASABI_MISSING_SUPERTYPES: ");
      message.append(missingSupertypes.stream().sorted().collect(Collectors.joining(", ")));
      return message.toString();
    }

    /** {@code memberType} and the types enclosing it, outermost first. */
    private static List<TypeElement> enclosingChain(TypeElement memberType) {
      List<TypeElement> chain = new ArrayList<>();
      for (Element type = memberType;
          type instanceof TypeElement;
          type = type.getEnclosingElement()) {
        chain.add((TypeElement) type);
      }
      Collections.reverse(chain);
      return chain;
    }

    /**
     * Why no spelling of the member type at {@code path} avoids the missing supertypes, or null if
     * the declaring-type, fully qualified and imported spellings do.
     */
    @Nullable
    private String whyNoSpellingNames(List<TypeElement> chain, TreePath path) {
      Scope scope = Objects.requireNonNull(trees.getScope(path));
      for (TypeElement type : chain) {
        if (!trees.isAccessible(scope, type)) {
          TypeElement from = scope.getEnclosingClass();
          return String.format(
              "%s is not accessible from %s",
              type.getQualifiedName(), from == null ? "this file" : from.getQualifiedName());
        }
      }
      TypeMirror referenced = trees.getTypeMirror(typePath(path));
      if (referenced instanceof DeclaredType) {
        for (TypeMirror enclosing = ((DeclaredType) referenced).getEnclosingType();
            enclosing instanceof DeclaredType;
            enclosing = ((DeclaredType) enclosing).getEnclosingType()) {
          if (!((DeclaredType) enclosing).getTypeArguments().isEmpty()) {
            return String.format(
                "it is an inner class of %s, and a qualified name would drop the type arguments",
                enclosing);
          }
        }
      }
      return null;
    }

    /** The path of the whole type at {@code path}, including its type arguments. */
    private static TreePath typePath(TreePath path) {
      TreePath parent = path.getParentPath();
      return parent != null && parent.getLeaf().getKind() == Tree.Kind.PARAMETERIZED_TYPE
          ? parent
          : path;
    }

    /**
     * Whether a single-type import of the member type compiles in {@code unit}: every type in
     * {@code chain} is accessible at the top level of the file, and no other type there has the
     * member type's simple name.
     */
    private boolean isImportable(List<TypeElement> chain, CompilationUnitTree unit) {
      Scope scope = Objects.requireNonNull(trees.getScope(new TreePath(unit)));
      for (TypeElement type : chain) {
        if (!trees.isAccessible(scope, type)) {
          return false;
        }
      }
      return !simpleNameIsTaken(chain.get(chain.size() - 1), unit);
    }

    /**
     * Whether a type parameter or a member type of a class enclosing {@code path} gives {@code
     * type}'s simple name to another type. That name then wins over an import, and over a top-level
     * type, when source-only ABI generation cannot see the inherited member type.
     */
    private boolean isShadowed(TypeElement type, TreePath path) {
      Name simpleName = type.getSimpleName();
      for (TreePath current = path; current != null; current = current.getParentPath()) {
        Tree leaf = current.getLeaf();
        if (leaf instanceof MethodTree
            && Objects.requireNonNull(((MethodTree) leaf).getTypeParameters()).stream()
                .anyMatch(
                    parameter ->
                        Objects.requireNonNull(parameter.getName()).contentEquals(simpleName))) {
          return true;
        }
        if (!(leaf instanceof ClassTree)) {
          continue;
        }
        if (Objects.requireNonNull(((ClassTree) leaf).getTypeParameters()).stream()
            .anyMatch(
                parameter ->
                    Objects.requireNonNull(parameter.getName()).contentEquals(simpleName))) {
          return true;
        }
        Element enclosing = trees.getElement(current);
        if (enclosing instanceof TypeElement) {
          for (TypeElement member :
              Objects.requireNonNull(
                  ElementFilter.typesIn(elements.getAllMembers((TypeElement) enclosing)))) {
            if (member.getSimpleName().contentEquals(simpleName) && !member.equals(type)) {
              return true;
            }
          }
        }
      }
      return false;
    }

    /**
     * Whether a single import or a top-level type of {@code unit} gives {@code type}'s simple name
     * to another type.
     */
    private static boolean simpleNameIsTaken(TypeElement type, CompilationUnitTree unit) {
      Name simpleName = type.getSimpleName();
      String qualifiedName = type.getQualifiedName().toString();
      for (ImportTree importTree : unit.getImports()) {
        Tree imported = importTree.getQualifiedIdentifier();
        if (imported instanceof MemberSelectTree
            && ((MemberSelectTree) imported).getIdentifier().contentEquals(simpleName)
            && !imported.toString().equals(qualifiedName)) {
          return true;
        }
      }
      String unitPackage = packageName(unit);
      for (Tree declaration : unit.getTypeDecls()) {
        if (declaration instanceof ClassTree) {
          Name declared = ((ClassTree) declaration).getSimpleName();
          String declaredName =
              unitPackage.isEmpty() ? declared.toString() : unitPackage + "." + declared;
          if (declared.contentEquals(simpleName) && !declaredName.equals(qualifiedName)) {
            return true;
          }
        }
      }
      return false;
    }

    /**
     * Whether the simple name of the top-level type {@code top} names it in {@code unit} without
     * another import: it is in the same package or {@code java.lang}, or imported already.
     */
    private static boolean simpleNameIsVisible(TypeElement top, CompilationUnitTree unit) {
      Element enclosing = top.getEnclosingElement();
      String topPackage =
          enclosing instanceof PackageElement
              ? ((PackageElement) enclosing).getQualifiedName().toString()
              : "";
      if (topPackage.equals(packageName(unit)) || topPackage.equals("java.lang")) {
        return true;
      }
      for (ImportTree importTree : unit.getImports()) {
        if (importTree.isStatic()) {
          continue;
        }
        String imported = importTree.getQualifiedIdentifier().toString();
        if (imported.contentEquals(top.getQualifiedName()) || imported.equals(topPackage + ".*")) {
          return true;
        }
      }
      return false;
    }

    private static String packageName(CompilationUnitTree unit) {
      return unit.getPackageName() == null ? "" : unit.getPackageName().toString();
    }

    /**
     * Whether code outside {@code topLevel} can subclass a class that inherits the methods of
     * {@code type}, which is or is nested in a private class: a class it can name that is not
     * final, and is {@code type} or a subtype of it.
     */
    private boolean isReachableThroughAccessibleClass(TypeElement type, TypeElement topLevel) {
      return subclassableSupertypes
          .computeIfAbsent(topLevel, this::subclassableSupertypes)
          .contains(type);
    }

    /**
     * The classes of {@code topLevel} that code outside it can name and that are not final, with
     * their supertypes. Code outside names {@code topLevel} and the member classes of every class
     * it names that are not private (see {@link #memberClasses}). A final class has no subclass
     * that could copy the bridges it inherits.
     */
    private Set<TypeElement> subclassableSupertypes(TypeElement topLevel) {
      Map<TypeElement, List<TypeElement>> members = new HashMap<>();
      Set<TypeElement> nameable = new LinkedHashSet<>();
      Deque<TypeElement> queue = new ArrayDeque<>();
      queue.add(topLevel);
      while (!queue.isEmpty()) {
        TypeElement next = queue.removeFirst();
        if (!nameable.add(next)) {
          continue;
        }
        queue.addAll(memberClasses(next, topLevel, members));
      }
      Set<TypeElement> result = new HashSet<>();
      for (TypeElement type : nameable) {
        if (!type.getModifiers().contains(Modifier.FINAL)) {
          result.add(type);
          addSupertypes(type, result);
        }
      }
      return result;
    }

    /**
     * The member classes of {@code type} that are not private and that {@code topLevel} declares:
     * those {@code type} declares, and those it inherits from its supertypes in {@code topLevel}
     * unless a member class {@code type} declares, private or not, hides them by name (JLS 8.5).
     * Only a class of {@code topLevel} can extend one of its private classes, so supertypes outside
     * it pass on none of the classes this check looks for.
     */
    private List<TypeElement> memberClasses(
        TypeElement type, TypeElement topLevel, Map<TypeElement, List<TypeElement>> members) {
      List<TypeElement> known = members.get(type);
      if (known != null) {
        return known;
      }
      List<TypeElement> result = new ArrayList<>();
      Set<String> declared = new HashSet<>();
      for (TypeElement member :
          Objects.requireNonNull(ElementFilter.typesIn(type.getEnclosedElements()))) {
        declared.add(member.getSimpleName().toString());
        if (!isPrivate(member)) {
          result.add(member);
        }
      }
      List<TypeMirror> supertypes = new ArrayList<>(type.getInterfaces());
      supertypes.add(type.getSuperclass());
      for (TypeMirror supertype : supertypes) {
        if (!(supertype instanceof DeclaredType)
            || !(((DeclaredType) supertype).asElement() instanceof TypeElement)) {
          continue;
        }
        TypeElement supertypeElement = (TypeElement) ((DeclaredType) supertype).asElement();
        if (outermostClass(supertypeElement) != topLevel) {
          continue;
        }
        for (TypeElement inherited : memberClasses(supertypeElement, topLevel, members)) {
          if (!declared.contains(inherited.getSimpleName().toString())) {
            result.add(inherited);
          }
        }
      }
      members.put(type, result);
      return result;
    }

    private static TypeElement outermostClass(TypeElement type) {
      TypeElement result = type;
      for (Element scope = type.getEnclosingElement();
          scope instanceof TypeElement;
          scope = scope.getEnclosingElement()) {
        result = (TypeElement) scope;
      }
      return result;
    }

    /**
     * Whether code outside the top-level class can use the declaration of {@code element} against
     * an ABI. It can when no class enclosing {@code element} is private. Otherwise it reaches a
     * private member class's members only through a class accessible outside the top-level class
     * that inherits them, so the innermost class enclosing {@code element}, or a private class
     * enclosing that, has to be a supertype, directly or indirectly, of such a class. A private
     * class that only appears in accessible signatures does not count: code outside cannot use its
     * members against either ABI.
     */
    private boolean isReachableFromOutside(Element element) {
      List<TypeElement> enclosingTypes = new ArrayList<>();
      for (Element scope = element; scope != null; scope = scope.getEnclosingElement()) {
        if (scope instanceof TypeElement) {
          enclosingTypes.add((TypeElement) scope);
        }
      }
      if (enclosingTypes.stream().noneMatch(ValidatingListener::isPrivate)) {
        return true;
      }
      Set<TypeElement> exposed =
          exposedSupertypes.computeIfAbsent(
              enclosingTypes.get(enclosingTypes.size() - 1), ValidatingListener::exposedSupertypes);
      for (int i = 0; i < enclosingTypes.size(); i++) {
        TypeElement type = enclosingTypes.get(i);
        if ((i == 0 || isPrivate(type)) && exposed.contains(type)) {
          return true;
        }
      }
      return false;
    }

    /**
     * The supertypes, direct or indirect, of {@code topLevel} and of the classes nested in it that
     * code outside it can access.
     */
    private static Set<TypeElement> exposedSupertypes(TypeElement topLevel) {
      Set<TypeElement> supertypes = new HashSet<>();
      Deque<TypeElement> accessible = new ArrayDeque<>();
      accessible.add(topLevel);
      while (!accessible.isEmpty()) {
        TypeElement type = accessible.removeFirst();
        addSupertypes(type, supertypes);
        for (TypeElement member :
            Objects.requireNonNull(ElementFilter.typesIn(type.getEnclosedElements()))) {
          if (!isPrivate(member)) {
            accessible.add(member);
          }
        }
      }
      return supertypes;
    }

    private static boolean isPrivate(Element element) {
      return element.getModifiers().contains(Modifier.PRIVATE);
    }

    private static void addSupertypes(TypeElement type, Set<TypeElement> supertypes) {
      List<TypeMirror> direct = new ArrayList<>(type.getInterfaces());
      direct.add(type.getSuperclass());
      for (TypeMirror supertype : direct) {
        if (supertype instanceof DeclaredType) {
          Element supertypeElement = ((DeclaredType) supertype).asElement();
          if (supertypeElement instanceof TypeElement
              && supertypes.add((TypeElement) supertypeElement)) {
            addSupertypes((TypeElement) supertypeElement, supertypes);
          }
        }
      }
    }

    /**
     * Whether references from {@code element} are left out of both ABIs: it is, or is inside, a
     * private field, method or constructor, or a local or anonymous class. Private member types are
     * not left out; both ABIs keep them with their non-private members.
     */
    private static boolean isOutsideAbi(Element element) {
      for (Element scope = element; scope != null; scope = scope.getEnclosingElement()) {
        if (scope instanceof TypeElement) {
          NestingKind nestingKind = ((TypeElement) scope).getNestingKind();
          if (nestingKind == NestingKind.LOCAL || nestingKind == NestingKind.ANONYMOUS) {
            return true;
          }
        } else if (scope.getModifiers().contains(Modifier.PRIVATE)) {
          return true;
        }
      }
      return false;
    }

    private void collectMissingConstantProviders(
        VariableElement constant, Set<VariableElement> visited, Set<String> missingProviders) {
      if (!visited.add(constant)) {
        return;
      }
      TreePath declaration = trees.getPath(constant);
      if (declaration != null && declaration.getLeaf() instanceof VariableTree) {
        Tree initializer = ((VariableTree) declaration.getLeaf()).getInitializer();
        if (initializer != null) {
          new TreePathScanner<Void, Void>() {
            @Override
            public Void visitIdentifier(IdentifierTree node, Void unused) {
              inspectConstant();
              return null;
            }

            @Override
            public Void visitMemberSelect(MemberSelectTree node, Void unused) {
              inspectConstant();
              return null;
            }

            private void inspectConstant() {
              Element element = trees.getElement(getCurrentPath());
              if (element instanceof VariableElement
                  && ((VariableElement) element).getConstantValue() != null) {
                collectReferenceProviders(
                    getCurrentPath(), (VariableElement) element, missingProviders);
                collectMissingConstantProviders(
                    (VariableElement) element, visited, missingProviders);
              }
            }
          }.scan(new TreePath(declaration, initializer), null);
        }
        return;
      }
      TypeElement owner = (TypeElement) constant.getEnclosingElement();
      if (!fileManager.typeWillBeAvailable(owner)) {
        missingProviders.add(owner.getQualifiedName().toString());
      }
    }

    /**
     * Adds the classes that source-only ABI generation needs, and will not have, to resolve the
     * constant reference at {@code reference} as the full compilation did: the classes its
     * qualifier names, and those that {@code Resolve.findField} searches for the field, from the
     * qualifier or, for a simple name, from the enclosing classes and then the static import that
     * supplies it in the reference's own compilation unit. A simple name that none of them supplies
     * names the field's class.
     */
    private void collectReferenceProviders(
        TreePath reference, VariableElement constant, Set<String> missingProviders) {
      TypeElement declarer = (TypeElement) constant.getEnclosingElement();
      Tree leaf = reference.getLeaf();
      if (leaf instanceof MemberSelectTree) {
        TreePath qualifier = new TreePath(reference, ((MemberSelectTree) leaf).getExpression());
        Element qualifierElement = trees.getElement(qualifier);
        if (qualifierElement instanceof TypeElement) {
          collectTypeNameProviders(qualifier, missingProviders);
          collectSearchProviders((TypeElement) qualifierElement, declarer, false, missingProviders);
        }
        // An expression qualifier does not make a constant expression.
        return;
      }
      if (collectScopeProviders(reference, declarer, missingProviders)) {
        return;
      }
      UnitImports unitImports = importsOf(reference.getCompilationUnit());
      for (List<TreePath> containers :
          List.of(
              unitImports.namedStatic.getOrDefault(constant.getSimpleName(), List.of()),
              unitImports.onDemandStatic)) {
        boolean supplied = false;
        for (TreePath container : containers) {
          TypeElement type = (TypeElement) Objects.requireNonNull(trees.getElement(container));
          if (reaches(type, declarer, new HashSet<>())) {
            supplied = true;
            collectTypeNameProviders(container, missingProviders);
            // javac reads every supertype of a statically imported class.
            collectSearchProviders(type, declarer, true, missingProviders);
          }
        }
        if (supplied) {
          return;
        }
      }
      missingProviders.add(declarer.getQualifiedName().toString());
    }

    /** Adds the unavailable classes that javac reads to resolve the type named at {@code path}. */
    private void collectTypeNameProviders(TreePath path, Set<String> missingProviders) {
      TypeElement type = (TypeElement) Objects.requireNonNull(trees.getElement(path));
      Tree leaf = path.getLeaf();
      if (type.getNestingKind() == NestingKind.MEMBER) {
        TypeElement declarer = (TypeElement) Objects.requireNonNull(type.getEnclosingElement());
        if (leaf instanceof MemberSelectTree) {
          TreePath qualifier = new TreePath(path, ((MemberSelectTree) leaf).getExpression());
          Element qualifierElement = trees.getElement(qualifier);
          if (qualifierElement instanceof TypeElement) {
            collectTypeNameProviders(qualifier, missingProviders);
            collectSearchProviders(
                (TypeElement) qualifierElement, declarer, false, missingProviders);
            return;
          }
        } else {
          if (collectScopeProviders(path, declarer, missingProviders)) {
            return;
          }
          TreePath importLocation = importsOf(path.getCompilationUnit()).singleType.get(type);
          if (importLocation != null) {
            collectTypeNameProviders(importLocation, missingProviders);
            return;
          }
        }
        for (Element scope = declarer;
            scope instanceof TypeElement;
            scope = scope.getEnclosingElement()) {
          if (!fileManager.typeWillBeAvailable((TypeElement) scope)) {
            missingProviders.add(((TypeElement) scope).getQualifiedName().toString());
          }
        }
      }
      if (!fileManager.typeWillBeAvailable(type)) {
        missingProviders.add(type.getQualifiedName().toString());
      }
    }

    /**
     * Adds the classes needed to find a member of {@code declarer} by simple name at {@code path}:
     * javac searches the enclosing classes, innermost first, up to the first one that has the
     * member.
     *
     * @return whether an enclosing class has the member
     */
    private boolean collectScopeProviders(
        TreePath path, TypeElement declarer, Set<String> missingProviders) {
      for (TypeElement scope : memberScopes(path)) {
        if (reaches(scope, declarer, new HashSet<>())) {
          collectSearchProviders(scope, declarer, false, missingProviders);
          return true;
        }
        // Searched without success: only classes whose completion fails matter.
        searchReducedClasspath(
            scope, declarer, false, new HashSet<>(), missingProviders, new HashSet<>());
      }
      return false;
    }

    /**
     * Adds the classes needed to find a member of {@code declarer} from {@code start}, which has it
     * in the full compilation: the classes whose completion fails, and, when the member is out of
     * reach, the unavailable supertypes that lead to it.
     */
    private void collectSearchProviders(
        TypeElement start,
        TypeElement declarer,
        boolean searchPastDeclarer,
        Set<String> missingProviders) {
      Set<TypeElement> skipped = new LinkedHashSet<>();
      if (searchReducedClasspath(
          start, declarer, searchPastDeclarer, new HashSet<>(), missingProviders, skipped)) {
        return;
      }
      for (TypeElement type : skipped) {
        if (reaches(type, declarer, new HashSet<>())) {
          missingProviders.add(type.getQualifiedName().toString());
          searchReducedClasspath(
              type,
              declarer,
              searchPastDeclarer,
              new HashSet<>(),
              missingProviders,
              new HashSet<>());
        }
      }
    }

    /**
     * The imports of one compilation unit. A reference followed into another unit of this
     * compilation, such as the initializer of a constant declared there, resolves against that
     * unit's imports.
     */
    private static final class UnitImports {
      private final Map<Name, List<TreePath>> namedStatic = new HashMap<>();
      private final List<TreePath> onDemandStatic = new ArrayList<>();
      private final Map<Element, TreePath> singleType = new HashMap<>();
    }

    private UnitImports importsOf(CompilationUnitTree unit) {
      return importsByUnit.computeIfAbsent(unit, this::readImports);
    }

    private UnitImports readImports(CompilationUnitTree unit) {
      UnitImports result = new UnitImports();
      TreePath unitPath = new TreePath(unit);
      for (ImportTree importTree : unit.getImports()) {
        if (!(importTree.getQualifiedIdentifier() instanceof MemberSelectTree)) {
          continue;
        }
        MemberSelectTree imported = (MemberSelectTree) importTree.getQualifiedIdentifier();
        TreePath importedPath = new TreePath(new TreePath(unitPath, importTree), imported);
        boolean onDemand = imported.getIdentifier().contentEquals("*");
        if (!importTree.isStatic()) {
          if (!onDemand) {
            Element type = trees.getElement(importedPath);
            if (type instanceof TypeElement) {
              result.singleType.put(type, importedPath);
            }
          }
          continue;
        }
        TreePath container = new TreePath(importedPath, imported.getExpression());
        if (!(trees.getElement(container) instanceof TypeElement)) {
          continue;
        }
        if (onDemand) {
          result.onDemandStatic.add(container);
        } else {
          result
              .namedStatic
              .computeIfAbsent(imported.getIdentifier(), ignored -> new ArrayList<>())
              .add(container);
        }
      }
      return result;
    }

    /**
     * The classes whose members javac searches for a simple name at {@code path}, innermost first.
     * A class header sees the members of the enclosing classes only.
     */
    private List<TypeElement> memberScopes(TreePath path) {
      List<TypeElement> scopes = new ArrayList<>();
      Tree child = path.getLeaf();
      for (TreePath parent = path.getParentPath();
          parent != null;
          parent = parent.getParentPath()) {
        Tree leaf = parent.getLeaf();
        if (leaf instanceof ClassTree && ((ClassTree) leaf).getMembers().contains(child)) {
          scopes.add((TypeElement) Objects.requireNonNull(trees.getElement(parent)));
        }
        child = leaf;
      }
      return scopes;
    }

    /**
     * Whether {@code Resolve.findField} or {@code findMemberType} reaches {@code declarer} from
     * {@code type} in the full compilation.
     */
    private boolean reaches(TypeElement type, TypeElement declarer, Set<TypeElement> visited) {
      if (type.equals(declarer)) {
        return true;
      }
      if (!visited.add(type)) {
        return false;
      }
      for (TypeMirror supertype : directSupertypes(type)) {
        if (supertype.getKind() == TypeKind.DECLARED
            && reaches((TypeElement) ((DeclaredType) supertype).asElement(), declarer, visited)) {
          return true;
        }
      }
      return false;
    }

    /**
     * Searches like {@code Resolve.findField} or {@code findMemberType} does in source-only ABI
     * generation: from {@code type}, its superclass and every interface, recursively, except the
     * supertypes of {@code declarer} unless {@code searchPastDeclarer}. A class compiled in this
     * run sees an unavailable supertype as an error type, which javac skips: it goes to {@code
     * skipped}. javac fails to complete an unavailable supertype of any other class: it goes to
     * {@code missingProviders}, as does an unresolved supertype.
     *
     * @return whether {@code declarer} is reached
     */
    private boolean searchReducedClasspath(
        TypeElement type,
        TypeElement declarer,
        boolean searchPastDeclarer,
        Set<TypeElement> visited,
        Set<String> missingProviders,
        Set<TypeElement> skipped) {
      if (!visited.add(type)) {
        return false;
      }
      boolean found = type.equals(declarer);
      if (found && !searchPastDeclarer) {
        return true;
      }
      boolean compiledInCurrentRun = fileManager.isCompiledInCurrentRun(type);
      for (TypeMirror supertype : directSupertypes(type)) {
        if (supertype.getKind() != TypeKind.DECLARED) {
          if (supertype.getKind() != TypeKind.NONE) {
            missingProviders.add(supertype.toString());
          }
          continue;
        }
        TypeElement element = (TypeElement) ((DeclaredType) supertype).asElement();
        if (!fileManager.typeWillBeAvailable(element)) {
          if (compiledInCurrentRun) {
            skipped.add(element);
            continue;
          }
          missingProviders.add(element.getQualifiedName().toString());
        }
        found |=
            searchReducedClasspath(
                element, declarer, searchPastDeclarer, visited, missingProviders, skipped);
      }
      return found;
    }

    private static List<TypeMirror> directSupertypes(TypeElement type) {
      List<TypeMirror> supertypes = new ArrayList<>();
      supertypes.add(type.getSuperclass());
      supertypes.addAll(type.getInterfaces());
      return supertypes;
    }

    @Override
    public void onConstantReferenceFound(
        VariableElement constant, TreePath path, Element referencingElement) {
      if (reducedClasspathChecksOnly) {
        if (constant.getConstantValue() == null
            || isInDiscardedSourceAnnotation(path)
            || isOutsideAbi(referencingElement)) {
          return;
        }
        Set<String> missingProviders = new TreeSet<>();
        collectReferenceProviders(path, constant, missingProviders);
        collectMissingConstantProviders(constant, new HashSet<>(), missingProviders);
        if (!missingProviders.isEmpty()) {
          trees.printMessage(
              messageKind,
              String.format(
                  "This constant requires unavailable providers during source-only ABI"
                      + " generation.\n"
                      + "Add the providers of the following classes to source_only_abi_deps in"
                      + " %s.\n"
                      + "SOURCE_ONLY_ABI_MISSING_CONSTANT_PROVIDERS: %s",
                  ruleInfo.getRuleName(), String.join(", ", missingProviders)),
              path.getLeaf(),
              path.getCompilationUnit());
        }
        return;
      }
      TypeElement constantEnclosingType = (TypeElement) constant.getEnclosingElement();

      if (fileManager.typeWillBeAvailable(constantEnclosingType)) {
        // All good!
        return;
      }

      String owningTarget = fileManager.getOwningTarget(constant);
      trees.printMessage(
          messageKind,
          String.format(
              "This constant will not be available during source-only ABI generation.\n"
                  + "To fix, add %s to this target's source_only_abi_deps.\n"
                  + "A better fix is to move %s to a new rule that contains only\n"
                  + "constants, and add that rule to this target's source_only_abi_deps.\n",
              owningTarget, constant.getEnclosingElement().getSimpleName()),
          path.getLeaf(),
          path.getCompilationUnit());
    }
  }
}
