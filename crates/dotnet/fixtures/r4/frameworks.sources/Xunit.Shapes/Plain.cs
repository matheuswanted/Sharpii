using F = Xunit.FactAttribute;

namespace Xunit.Shapes.Plain;

public class PlainTests
{
    [Fact]
    public void Plain_Fact() { }

    [Fact(Skip = "skipped on purpose")]
    public void Skipped_Fact() { }

    [Xunit.Fact]
    public void Qualified_Attribute() { }

    [FactAttribute]
    public void Long_Attribute_Name() { }

    [F]
    public void Aliased_Attribute() { }

    [Trait("area", "x"), Fact]
    public void Fact_After_Another_Attribute() { }

    [Trait("area", "x")]
    [Fact]
    public void Fact_On_Its_Own_Line() { }

    [Fact(DisplayName = "A custom display name")]
    public void Custom_Display_Name() { }

    [Fact]
    public async Task Async_Fact() => await Task.CompletedTask;

    [Fact]
    public void Overloaded() { }

    // An overload that is not a test: same name, no attribute.
    private void Overloaded(int ignored) { }

    // Not tests: mentions of the attribute inside a method body and a nameof.
    public string Mentions_The_Attribute_In_The_Body()
    {
        var type = typeof(FactAttribute);
        return nameof(FactAttribute) + type.Name;
    }

    [Theory]
    [InlineData(1, "one")]
    [InlineData(2, "two")]
    public void Theory_With_Rows(int number, string name) { }

    [Theory]
    [InlineData(3)]
    public void Theory_One_Row(int number) { }

    [Theory]
    [MemberData(nameof(Rows))]
    public void Theory_From_Member_Data(int number) { }

    public static IEnumerable<object[]> Rows() { yield return new object[] { 1 }; yield return new object[] { 2 }; }

    // Not a test: no attribute.
    public void Helper() { }

    public class Nested
    {
        [Fact]
        public void In_A_Nested_Class() { }
    }
}

public class GenericTests<T>
{
    [Fact]
    public void In_A_Generic_Class() { }

    [Fact]
    public void Generic_Method<U>() { }
}

public partial class SplitTests
{
    [Fact]
    public void From_The_First_File() { }
}

public static class StaticHolder
{
    // A helper holding a mention of the attribute only.
    public static readonly Type FactType = typeof(FactAttribute);
}
