using NUnit.Framework;

namespace NUnit.Shapes;

[TestFixture]
public class NUnitTests
{
    [Test]
    public void Plain_Test() { }

    [Test, Category("slow")]
    public void Test_With_Category() { }

    [TestCase(1)]
    [TestCase(2)]
    public void Test_Case_Rows(int number) { }

    [TestCase(3, ExpectedResult = 3)]
    public int Test_Case_With_Result(int number) => number;

    [TestCaseSource(nameof(Numbers))]
    public void Test_Case_Source(int number) { }

    private static IEnumerable<int> Numbers() { yield return 1; yield return 2; }

    [Theory]
    public void Nunit_Theory(bool value) { }

    [Test]
    [Explicit]
    public void Explicit_Test() { }

    [Test]
    public void Mentions_In_Body()
    {
        var name = nameof(TestAttribute);
        Assert.That(name, Is.Not.Null);
    }

    public class Inner
    {
        [Test]
        public void In_An_Inner_Fixture() { }
    }
}

public class NoFixtureAttributeTests
{
    [Test]
    public void Fixture_Attribute_Is_Optional() { }
}

public sealed class FlakyTestAttribute : TestAttribute
{
}

public class DerivedNUnitTests
{
    [FlakyTest]
    public void Derived_Test() { }
}
