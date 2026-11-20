using FluentAssertions;
using Xunit;
using Xunit.Abstractions;

namespace Demo.Tests;

public class SampleTests(ITestOutputHelper output)
{
    [Fact]
    public void Passes_AndWritesOutput()
    {
        output.WriteLine("hello from a passing test");
        (1 + 1).Should().Be(2);
    }

    [Fact]
    public void Fails_WithExpectedActual()
    {
        output.WriteLine("about to fail");
        var actual = "hello world";
        actual.Should().Be("hello there");
    }

    [Fact]
    public void Throws_FromNestedCall() => Level1();

    [Fact(Skip = "demo skipped test")]
    public void Skipped_Test() { }

    [Fact]
    public async Task Slow_Test() { await Task.Delay(4000); }

    [Theory]
    [InlineData(1, 1)]
    [InlineData(2, 3)]
    public void Theory_OneFails(int a, int b) => a.Should().Be(b);

    static void Level1() => Level2();
    static void Level2() => throw new InvalidOperationException("boom from level 2");
}
