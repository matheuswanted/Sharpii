// SYNTHETIC: file-scoped namespace with a dotted name, a test class without a public modifier and a static helper.
namespace Synthetic.File.Scoped;

public class FileScopedTests
{
    [Xunit.Fact]
    public void Works() { }

    [Xunit.Fact(DisplayName = "A readable name (with parens)")]
    public void HasDisplayName() { }
}

internal class InternalTests
{
    [Xunit.Fact] public void InternalMethod() { }
}
