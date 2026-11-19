// SYNTHETIC: shapes the real test target does not contain: global namespace, block-scoped namespace,
// nested class, generic class, abstract base with inherited tests, partial class, derived attribute.
using Xunit;

public class GlobalNamespaceTests
{
    [Fact] public void InGlobalNamespace() { }
}

namespace Synthetic.Block
{
    public class Outer
    {
        public class Inner
        {
            [Fact] public void NestedMethod() { }
        }

        [Fact] public void OuterMethod() { }

        [Theory]
        [InlineData(1)]
        [InlineData(2)]
        public void Overloaded(int n) { }

        [Fact] public void Overloaded() { }
    }

    public class GenericTests<T>
    {
        [Fact] public void GenericClassMethod() { }
    }

    public abstract class BaseTests
    {
        [Fact] public void InheritedMethod() { }
    }

    public class DerivedTests : BaseTests
    {
        [Fact] public void OwnMethod() { }
    }

    public partial class SplitTests
    {
        [Fact] public void FirstHalf() { }
    }

    public partial class SplitTests
    {
        [Fact] public void SecondHalf() { }
    }

    public sealed class MyFactAttribute : FactAttribute { }

    public class DerivedAttributeTests
    {
        [MyFact] public void UsesDerivedAttribute() { }
    }

    public class NoTests
    {
        public void NotATest() { }
    }
}
