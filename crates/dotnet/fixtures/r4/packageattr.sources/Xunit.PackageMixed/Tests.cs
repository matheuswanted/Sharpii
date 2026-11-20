using Attrs.Lib;
using Xunit;

namespace Xunit.PackageMixed;

public class MixedTests
{
    [Fact]
    public void Plain_Fact() { }

    [LibFact]
    public void Package_Fact() { }
}
